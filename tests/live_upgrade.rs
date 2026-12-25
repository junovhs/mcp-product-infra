//! An update installed while a session is open: a real server process whose
//! program file is replaced the way installers do it, called through one pair of
//! pipes from beginning to end.
#![cfg(unix)]

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{channel, Receiver};
use std::time::Duration;

/// Longer than an install needs to settle, and than an idle server takes to look.
const SETTLE: Duration = Duration::from_millis(3200);
const LONG: Duration = Duration::from_secs(25);

fn built(version: &str) -> PathBuf {
    // How deep a test program lies below `examples`' neighbours depends on Cargo's version.
    let test = std::env::current_exe().unwrap();
    test.ancestors()
        .map(|dir| dir.join("examples").join(format!("app_v{version}")))
        .find(|app| app.is_file())
        .expect("build it with `cargo build --examples`; a plain `cargo test` does")
}

/// As dpkg and tar do: a new file under another name, then a rename. Another
/// process copies, because a program that this one has open for writing cannot
/// be started, and tests running beside this one inherit the open file.
fn install(from: &Path, to: &Path) {
    let next = to.with_extension("new");
    assert!(Command::new("cp")
        .arg(from)
        .arg(&next)
        .status()
        .unwrap()
        .success());
    std::fs::rename(&next, to).unwrap();
}

struct Session {
    child: Child,
    stdin: ChildStdin,
    frames: Receiver<Value>,
    _dir: tempfile::TempDir,
    program: PathBuf,
}

/// An AppImage opens a folder for its program and says so in two variables.
fn app_image(version: &str, dir: &Path) -> PathBuf {
    let folder = dir.join(format!("mount{version}"));
    std::fs::create_dir(&folder).unwrap();
    install(&built(version), &folder.join("app"));
    let image = dir.join(format!("v{version}.AppImage"));
    let (at, folder) = (
        dir.join("app").display().to_string(),
        folder.display().to_string(),
    );
    std::fs::write(&image, format!("#!/bin/sh\nexport APPIMAGE='{at}' APPDIR='{folder}' LIBS=\"{folder}/lib:$LIBS\"\nexec '{folder}/app' \"$@\"\n")).unwrap();
    std::fs::set_permissions(&image, PermissionsExt::from_mode(0o755)).unwrap();
    image
}

impl Session {
    fn open() -> Self {
        let dir = tempfile::tempdir().unwrap();
        Self::open_in(dir, &built("1"))
    }

    fn open_in(dir: tempfile::TempDir, first: &Path) -> Self {
        let program = dir.path().canonicalize().unwrap().join("app");
        install(first, &program);
        let mut child = Command::new(&program)
            .arg("--mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let (tx, frames) = channel();
        std::thread::spawn(move || {
            for line in stdout.lines().map_while(Result::ok) {
                let _ = tx.send(serde_json::from_str(&line).unwrap());
            }
        });
        let mut session = Self {
            child,
            stdin,
            frames,
            _dir: dir,
            program,
        };
        session.send(json!({ "id": 0, "method": "initialize", "params": {} }));
        let hello = session.next();
        assert_eq!(
            hello["result"]["capabilities"]["tools"]["listChanged"],
            true
        );
        session
    }

    fn send(&mut self, mut frame: Value) {
        frame["jsonrpc"] = json!("2.0");
        writeln!(self.stdin, "{frame}").unwrap();
    }

    fn call(&mut self, id: u64, arguments: Value) {
        self.send(json!({ "id": id, "method": "tools/call", "params": { "name": "version", "arguments": arguments } }));
    }

    fn next(&self) -> Value {
        self.frames.recv_timeout(LONG).expect("the server answers")
    }

    /// Closes the session and returns what the server wrote to its log.
    fn close(mut self) -> String {
        drop(self.stdin);
        assert!(self.child.wait().unwrap().success());
        let mut log = String::new();
        self.child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut log)
            .unwrap();
        assert_eq!(
            self.frames.try_iter().count(),
            0,
            "nothing was answered twice"
        );
        log
    }
}

fn answer(frame: &Value) -> (u64, &str) {
    (
        frame["id"].as_u64().unwrap(),
        frame["result"]["structuredContent"]["version"]
            .as_str()
            .unwrap(),
    )
}

const CHANGED: &str = "notifications/tools/list_changed";

#[test]
fn an_idle_session_moves_to_the_new_version_and_says_the_tools_changed() {
    let mut session = Session::open();
    session.call(1, json!({}));
    assert_eq!(answer(&session.next()), (1, "1"));
    install(&built("2"), &session.program);
    // Nobody asks anything: the server notices by itself.
    assert_eq!(session.next()["method"], CHANGED);
    session.send(json!({ "id": 2, "method": "tools/list" }));
    assert_eq!(
        session.next()["result"]["tools"].as_array().unwrap().len(),
        2
    );
    session.call(3, json!({}));
    let frame = session.next();
    assert_eq!(answer(&frame), (3, "2"));
    assert_eq!(
        frame["result"]["structuredContent"]["program"],
        json!(session.program)
    );
    assert_eq!(session.close().matches("closing 1").count(), 1);
}

#[test]
fn no_request_is_lost_or_answered_twice_by_a_switch() {
    let mut session = Session::open();
    // Running while the new version arrives, so the old one has to finish it.
    session.call(1, json!({ "ms": 3000 }));
    std::thread::sleep(Duration::from_millis(200));
    install(&built("2"), &session.program);
    assert_eq!(answer(&session.next()), (1, "1"));
    // The first of these makes the server switch, while the others are still on
    // their way. It is far larger than the pipe.
    session.call(2, json!({ "text": "x".repeat(3_000_000) }));
    for id in 3..200 {
        session.call(id, json!({}));
    }
    assert_eq!(session.next()["method"], CHANGED);
    let frames: Vec<Value> = (2..200).map(|_| session.next()).collect();
    let mut answers: Vec<_> = frames.iter().map(answer).collect();
    answers.sort_unstable();
    assert_eq!(answers, (2..200).map(|id| (id, "2")).collect::<Vec<_>>());
    let big = frames.iter().find(|f| f["id"] == 2).unwrap();
    assert_eq!(big["result"]["structuredContent"]["size"], 3_000_000);
    session.close();
}

#[test]
fn a_request_that_was_half_received_is_finished_by_the_new_version() {
    let mut session = Session::open();
    let frame = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": { "name": "version" } }).to_string();
    let (first, second) = frame.split_at(frame.len() / 2);
    session.stdin.write_all(first.as_bytes()).unwrap();
    install(&built("2"), &session.program);
    assert_eq!(session.next()["method"], CHANGED);
    writeln!(session.stdin, "{second}").unwrap();
    assert_eq!(answer(&session.next()), (1, "2"));
    session.close();
}

#[test]
fn a_new_version_that_does_not_start_is_left_alone() {
    let mut session = Session::open();
    let broken = session.program.with_extension("broken");
    std::fs::write(&broken, "#!/bin/sh\nexit 3\n").unwrap();
    std::fs::set_permissions(&broken, PermissionsExt::from_mode(0o755)).unwrap();
    install(&broken, &session.program);
    std::thread::sleep(SETTLE);
    session.call(1, json!({}));
    let frame = session.next();
    assert_eq!(answer(&frame), (1, "1"));
    assert_eq!(
        frame["result"]["structuredContent"]["program"],
        json!(session.program),
        "its path has no (deleted) in it"
    );
    // The repaired one is taken.
    install(&built("2"), &session.program);
    std::thread::sleep(SETTLE);
    session.call(2, json!({}));
    let frames = [session.next(), session.next()];
    assert_eq!(frames[0]["method"], CHANGED);
    assert_eq!(answer(&frames[1]), (2, "2"));
    assert_eq!(session.close().matches("does not start").count(), 1);
}

#[test]
#[cfg(target_os = "linux")]
fn an_app_in_an_app_image_follows_the_image() {
    let dir = tempfile::tempdir().unwrap();
    let at = dir.path().canonicalize().unwrap();
    let (old, new) = (app_image("1", &at), app_image("2", &at));
    let mut session = Session::open_in(dir, &old);
    session.call(1, json!({}));
    let frame = session.next();
    assert_eq!(answer(&frame), (1, "1"));
    assert_eq!(
        frame["result"]["structuredContent"]["program"],
        json!(at.join("mount1/app")),
        "helpers start without opening the image again"
    );
    install(&new, &session.program);
    assert_eq!(session.next()["method"], CHANGED);
    session.call(2, json!({}));
    let frame = session.next();
    assert_eq!(answer(&frame), (2, "2"));
    assert_eq!(
        frame["result"]["structuredContent"]["libs"],
        json!(format!("{}/lib:", at.join("mount2").display()))
    );
    session.close();
}

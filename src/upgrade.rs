//! Finding the installed program after it was replaced, and moving a running
//! stdio server to it.
//!
//! A host starts a server once and keeps it for as long as its session is open,
//! which can be days. An update installed meanwhile replaces the program file,
//! but not the process: the session goes on with the old tools, and on Linux
//! `current_exe()` turns into `<path> (deleted)`, so the server cannot start its
//! own helpers either. [`Program`] keeps the path right. [`Upgrade`] lets the
//! server become the new version between two requests, on the same pipes, so
//! neither the host nor the agent has to do anything.

use std::ffi::OsString;
use std::fs::Metadata;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

/// What tells one build of a program file from another.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Stamp(String);

impl Stamp {
    fn of(meta: &Metadata) -> Self {
        let modified = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos());
        #[cfg(unix)]
        let inode = std::os::unix::fs::MetadataExt::ino(meta);
        #[cfg(not(unix))]
        let inode = 0;
        Self(format!("{inode}-{}-{modified}", meta.len()))
    }

    fn at(file: &Path) -> Option<Self> {
        std::fs::metadata(file).ok().map(|meta| Self::of(&meta))
    }
}

/// The program this process runs, and where its installed version is.
#[derive(Debug)]
pub struct Program {
    exe: PathBuf,
    /// The AppImage that `exe` runs from.
    image: Option<PathBuf>,
    was: Option<Stamp>,
}

impl Program {
    /// The running program. Call it early: a program replaced before the first
    /// call can be told from the new one on Linux only, and not in an AppImage.
    pub fn current() -> &'static Self {
        static PROGRAM: OnceLock<Program> = OnceLock::new();
        PROGRAM.get_or_init(|| {
            let exe = std::env::current_exe().unwrap_or_default();
            // Linux names the file it unlinked; its replacement has the plain name.
            let exe = match crate::sidecar::strip_deleted_marker(&exe) {
                Some(plain) => plain,
                None => exe,
            };
            let image = image_of(&exe);
            let was = match &image {
                Some(image) => Stamp::at(image),
                // The running image itself, even when its file is gone.
                None if cfg!(target_os = "linux") => Stamp::at(Path::new("/proc/self/exe")),
                None => Stamp::at(&exe),
            };
            Self { exe, image, was }
        })
    }

    /// What to start for a helper process, also after an update has replaced
    /// the running program.
    pub fn path(&self) -> &Path {
        &self.exe
    }

    /// The file an update replaces: the program, or the AppImage it is in.
    pub fn installed(&self) -> &Path {
        self.image.as_deref().unwrap_or(&self.exe)
    }

    /// Whether another build is installed there now. False while there is no
    /// file, as in the middle of an install or after the app was removed.
    pub fn replaced(&self) -> bool {
        self.replacement().is_some()
    }

    fn replacement(&self) -> Option<Stamp> {
        let now = Stamp::at(self.installed())?;
        (self.was.as_ref()? != &now).then_some(now)
    }
}

/// The AppImage `exe` runs from. Whatever an AppImage starts inherits its
/// variables, so they count only for a program inside its folder.
fn image_of(exe: &Path) -> Option<PathBuf> {
    let folder = PathBuf::from(std::env::var_os("APPDIR")?)
        .canonicalize()
        .ok()?;
    let image = PathBuf::from(std::env::var_os("APPIMAGE")?);
    (cfg!(target_os = "linux") && exe.starts_with(folder) && image.is_file()).then_some(image)
}

/// How a stdio server moves to a newly installed version of its program. See
/// [`crate::ServerConfig::follow_upgrades`].
#[derive(Clone)]
pub struct Upgrade {
    #[cfg_attr(not(unix), allow(dead_code))]
    probe: Vec<OsString>,
    #[cfg_attr(not(unix), allow(dead_code))]
    before: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl Upgrade {
    /// `probe` are arguments that make the program exit at once with status 0,
    /// such as `--version`. A new version that cannot do that is left alone.
    pub fn new(probe: impl IntoIterator<Item = impl Into<OsString>>) -> Self {
        Self {
            probe: probe.into_iter().map(Into::into).collect(),
            before: None,
        }
    }

    /// Runs right before the switch, for what normally happens when the server
    /// ends: writing counters, closing files.
    pub fn before(mut self, hook: impl Fn() + Send + Sync + 'static) -> Self {
        self.before = Some(Arc::new(hook));
        self
    }
}

#[cfg(unix)]
pub(crate) use unix::Switch;
#[cfg(not(unix))]
pub(crate) enum Switch {}

#[cfg(unix)]
mod unix {
    use super::{Program, Stamp, Upgrade};
    use crate::manifest::HandlerCommand;
    use crate::process::{run_with_timeout, ProcessOutcome};
    use crate::server::ServerEvent;
    use std::fs::File;
    use std::io::{self, Read, Seek, Write};
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::process::CommandExt;
    use std::process::Command;
    use std::sync::{mpsc, Arc, Mutex, MutexGuard};
    use std::thread;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    /// The descriptor holding what the previous version had read but not answered.
    const RESUME: &str = "MCP_PRODUCT_INFRA_RESUME_FD";
    const CHECK_EVERY: Duration = Duration::from_secs(5);
    const PROBE_LIMIT: Duration = Duration::from_secs(20);
    /// An installer that copies instead of renaming needs a moment to finish.
    const SETTLED_AFTER: Duration = Duration::from_secs(2);

    /// Standard input, read so that no byte is lost across a switch: a byte is
    /// taken from the pipe only under the lock, and the switch holds the lock.
    #[derive(Clone)]
    pub(crate) struct Input(Arc<Mutex<Vec<u8>>>);

    impl Input {
        fn lock(&self) -> MutexGuard<'_, Vec<u8>> {
            self.0.lock().unwrap_or_else(|e| e.into_inner())
        }

        pub(crate) fn read_into(&self, events: mpsc::Sender<ServerEvent>) {
            let input = self.clone();
            // How much of what waits is known to hold no complete line.
            let mut seen = 0;
            thread::spawn(move || loop {
                {
                    let mut bytes = input.lock();
                    while let Some(end) = bytes[seen..].iter().position(|b| *b == b'\n') {
                        let line: Vec<u8> = bytes.drain(..=seen + end).collect();
                        seen = 0;
                        if events.send(line_event(&line)).is_err() {
                            return;
                        }
                    }
                    seen = bytes.len();
                }
                let mut ready = libc::pollfd {
                    fd: libc::STDIN_FILENO,
                    events: libc::POLLIN,
                    revents: 0,
                };
                if unsafe { libc::poll(&mut ready, 1, -1) } < 0 {
                    if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    let _ = events.send(ServerEvent::InputClosed);
                    return;
                }
                let mut bytes = input.lock();
                let mut chunk = [0u8; 64 * 1024];
                let n = unsafe {
                    libc::read(libc::STDIN_FILENO, chunk.as_mut_ptr().cast(), chunk.len())
                };
                match n {
                    1.. => bytes.extend_from_slice(&chunk[..n as usize]),
                    0 => {
                        if !bytes.is_empty() {
                            let _ = events.send(line_event(&std::mem::take(&mut *bytes)));
                        }
                        let _ = events.send(ServerEvent::InputClosed);
                        return;
                    }
                    _ => match io::Error::last_os_error().kind() {
                        io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock => {}
                        _ => {
                            let _ = events.send(ServerEvent::InputClosed);
                            return;
                        }
                    },
                }
            });
        }
    }

    fn line_event(bytes: &[u8]) -> ServerEvent {
        ServerEvent::Line(
            String::from_utf8_lossy(bytes)
                .trim_end_matches(['\n', '\r'])
                .to_owned(),
        )
    }

    /// Moves this server to the installed version of its program.
    pub(crate) struct Switch {
        upgrade: Upgrade,
        input: Input,
        /// A build that did not start, or that this process was just started
        /// from. Trying it again would never end.
        refused: Option<Stamp>,
        /// This process took over from an older version, whose tools its client
        /// still has listed. Not when the client has yet to say hello.
        pub(crate) announce: bool,
    }

    impl Switch {
        /// Call before the first thread starts.
        pub(crate) fn new(upgrade: Upgrade) -> Self {
            Program::current();
            let handed = std::env::var(RESUME).ok();
            std::env::remove_var(RESUME);
            let (refused, bytes) = handed
                .and_then(|fd| fd.parse().ok())
                .and_then(take_over)
                .map_or((None, Vec::new()), |(stamp, bytes)| (Some(stamp), bytes));
            Self {
                upgrade,
                announce: refused.is_some()
                    && !String::from_utf8_lossy(&bytes).contains("\"initialize\""),
                refused,
                input: Input(Arc::new(Mutex::new(bytes))),
            }
        }

        pub(crate) fn input(&self) -> Input {
            self.input.clone()
        }

        /// Wakes an idle server, so its client learns of new tools before it
        /// needs them.
        pub(crate) fn watch(&self, events: mpsc::Sender<ServerEvent>) {
            thread::spawn(move || loop {
                thread::sleep(CHECK_EVERY);
                if Program::current().replaced()
                    && events.send(ServerEvent::ProgramReplaced).is_err()
                {
                    return;
                }
            });
        }

        /// Whether a finished install is waiting to be used.
        pub(crate) fn due(&self) -> bool {
            let program = Program::current();
            // In a folder that is gone, most programs cannot start; a running one goes on.
            if std::env::current_dir().is_err() {
                return false;
            }
            program
                .replacement()
                .is_some_and(|new| Some(&new) != self.refused.as_ref())
                && std::fs::metadata(program.installed()).is_ok_and(|meta| settled(&meta))
        }

        /// Becomes the installed version, which then answers everything that
        /// `waiting` returns. Returns only when the switch did not happen, and
        /// hands that back.
        pub(crate) fn go(
            &mut self,
            waiting: impl FnOnce() -> Vec<ServerEvent>,
        ) -> Vec<ServerEvent> {
            let program = Program::current();
            let Some(new) = program.replacement() else {
                return waiting();
            };
            match probe(program, &self.upgrade) {
                Ok(()) => {}
                // Something still writes to it. The next look decides.
                Err(e) if e.kind() == io::ErrorKind::ExecutableFileBusy => return waiting(),
                Err(why) => {
                    eprintln!(
                        "mcp: the new {} does not start ({why}); staying on this version",
                        program.installed().display()
                    );
                    self.refused = Some(new);
                    return waiting();
                }
            }
            let rest = self.input.lock();
            let waiting = waiting();
            let mut lines = Vec::new();
            for event in &waiting {
                match event {
                    ServerEvent::Line(line) => lines.push(line.as_str()),
                    ServerEvent::ProgramReplaced | ServerEvent::Completed(_) => {}
                    // The session is ending. This version sees it off.
                    ServerEvent::InputClosed | ServerEvent::ParentGone => {
                        drop(rest);
                        self.refused = Some(new);
                        return waiting;
                    }
                }
            }
            let why = match hand_over(&new, &lines, &rest) {
                Ok(file) => {
                    if let Some(before) = &self.upgrade.before {
                        before();
                    }
                    let mut next = Command::new(program.installed());
                    if program.image.is_some() {
                        leave_image(&mut next);
                    }
                    next.args(std::env::args_os().skip(1))
                        .env(RESUME, file.as_raw_fd().to_string())
                        .exec()
                }
                Err(e) => e,
            };
            drop(rest);
            eprintln!("mcp: could not start the new version ({why}); staying on this one");
            if why.kind() != io::ErrorKind::ExecutableFileBusy {
                self.refused = Some(new);
            }
            waiting
        }
    }

    fn settled(meta: &std::fs::Metadata) -> bool {
        let changed =
            UNIX_EPOCH + Duration::new(meta.ctime().max(0) as u64, meta.ctime_nsec() as u32);
        // A clock that was set back must not hold an update off for good.
        SystemTime::now()
            .duration_since(changed)
            .map_or(true, |age| age > SETTLED_AFTER)
    }

    fn probe(program: &Program, upgrade: &Upgrade) -> io::Result<()> {
        let command = HandlerCommand {
            command: program.installed().display().to_string(),
            args: upgrade
                .probe
                .iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect(),
            cwd: None,
            env: Default::default(),
        };
        match run_with_timeout(&command, PROBE_LIMIT)? {
            ProcessOutcome::Completed { status, .. } if status.success() => Ok(()),
            ProcessOutcome::Completed { status, .. } => Err(io::Error::other(status.to_string())),
            ProcessOutcome::TimedOut { .. } => Err(io::Error::other("it did not answer in time")),
        }
    }

    /// An AppImage points the loader and more at the copies in its folder, which
    /// the next one must not use.
    fn leave_image(next: &mut Command) {
        let folder = std::env::var("APPDIR").unwrap_or_default();
        for (name, value) in std::env::vars_os() {
            let Some(value) = value.to_str().filter(|v| v.contains(&folder)) else {
                continue;
            };
            let rest: Vec<_> = value
                .split(':')
                .filter(|part| !part.contains(&folder))
                .collect();
            match rest.is_empty() {
                true => next.env_remove(name),
                false => next.env(name, rest.join(":")),
            };
        }
    }

    /// Writes what the next version needs into a file without a name, which it
    /// inherits. A pipe would do for small requests only.
    fn hand_over(new: &Stamp, lines: &[&str], rest: &[u8]) -> io::Result<File> {
        let mut name = [0u8; 8];
        getrandom::fill(&mut name).map_err(|e| io::Error::other(e.to_string()))?;
        let path =
            std::env::temp_dir().join(format!("mcp-resume-{:016x}", u64::from_ne_bytes(name)));
        let mut file = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)?;
        std::fs::remove_file(&path)?;
        writeln!(file, "{}", new.0)?;
        for line in lines {
            writeln!(file, "{line}")?;
        }
        file.write_all(rest)?;
        file.rewind()?;
        // Rust closes its files on exec; this one has to stay.
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFD, 0) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(file)
    }

    fn take_over(fd: i32) -> Option<(Stamp, Vec<u8>)> {
        // Only a file without a name can be ours; anything else stays untouched.
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        if fd <= libc::STDERR_FILENO
            || unsafe { libc::fstat(fd, &mut stat) } != 0
            || stat.st_nlink != 0
        {
            return None;
        }
        let mut all = Vec::new();
        unsafe { File::from_raw_fd(fd) }
            .read_to_end(&mut all)
            .ok()?;
        let end = all.iter().position(|b| *b == b'\n')?;
        let rest = all.split_off(end + 1);
        all.pop();
        Some((Stamp(String::from_utf8(all).ok()?), rest))
    }
}

//! Stdio MCP server runtime.
//!
//! Copy-first extraction source: `origin/ishoo/src/mcp/mod.rs`.
//! This module preserves Ishoo's important runtime shape:
//! - hand-written newline-delimited stdio JSON-RPC loop
//! - `initialize`, `tools/list`, `tools/call`, `ping`, and notifications handling
//! - structured tool responses (`content` plus `structuredContent`)
//! - independent execution policies: concurrent calls, a global FIFO, or named lanes
//! - optional resident-owner routing with fail-closed mutation recovery
//! - shutdown drain and parent-death watchdogs

use crate::registry::ToolRegistry;
use crate::response::{
    error_frame, error_frame_kinded, modernize_result_frame, result_frame, tool_ok,
};
use crate::sidecar::{self, OwnerEndpoint, OwnerRecovery, SidecarConfig};
use crate::types::kinds;
use crate::types::{
    ExecutionPolicy, ToolContext, INTERNAL_ERROR, INVALID_PARAMS, INVALID_REQUEST,
    METHOD_NOT_FOUND, OWNER_SERVICE_UNAVAILABLE, PARSE_ERROR,
};
use crate::upgrade::Switch;
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::io::{self, BufRead, Write};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub const DEFAULT_PROTOCOL_VERSION: &str = "2025-06-18";
/// The first stateless MCP revision supported by this dual-era stdio server.
pub const STATELESS_PROTOCOL_VERSION: &str = "2026-07-28";
/// JSON-RPC server-error code required when modern request metadata names a
/// protocol revision this server does not implement.
pub const UNSUPPORTED_PROTOCOL_VERSION: i64 = -32022;
#[cfg(unix)]
const TOOLS_CHANGED: &str = r#"{"jsonrpc":"2.0","method":"notifications/tools/list_changed"}"#;
const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &[
    STATELESS_PROTOCOL_VERSION,
    "2025-11-25",
    DEFAULT_PROTOCOL_VERSION,
    "2025-03-26",
    "2024-11-05",
];
const DEFAULT_SHUTDOWN_DRAIN: Duration = Duration::from_secs(120);
#[cfg(unix)]
const DEFAULT_PARENT_WATCHDOG_INTERVAL: Duration = Duration::from_secs(1);

pub type MutationHook =
    Arc<dyn Fn(&ToolContext, &str, &mut Value) -> Result<(), String> + Send + Sync + 'static>;

/// Pre-dispatch hook run before every known tool's handler: `(ctx, tool_name,
/// args)`. Returning `Err` short-circuits the call with that error and the
/// handler never runs — the generalization of a per-call readiness/freshness
/// gate (e.g. "refresh the index before any navigation tool answers"). The hook
/// filters by tool name itself; return `Ok(())` for tools it doesn't care about.
pub type BeforeToolHook = Arc<
    dyn Fn(&ToolContext, &str, &Value) -> Result<(), crate::types::ToolError>
        + Send
        + Sync
        + 'static,
>;

/// Client-side annotation of a completed tool reply: context, tool name,
/// original arguments (`null` when absent), and the complete JSON-RPC frame.
/// Runs once after local or resident-owner dispatch, for success and errors.
/// A panic discards annotations and returns the original completed reply.
pub type ToolResponseHook =
    Arc<dyn Fn(&ToolContext, &str, &Value, &mut Value) + Send + Sync + 'static>;

/// Where a completed tool call was executed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DispatchLocation {
    Local,
    ResidentOwner,
}

/// The outcome of a completed tool call. Failure kinds are the stable
/// machine-readable values from JSON-RPC `error.data.kind` (DEC-04).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DispatchOutcome {
    Success,
    Failure { kind: Option<String> },
}

/// Timing and routing facts for one completed `tools/call` request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DispatchRecord {
    pub tool_name: String,
    pub mutating: bool,
    pub execution: ExecutionPolicy,
    pub queue_wait: Duration,
    pub handler_duration: Option<Duration>,
    pub owner_round_trip: Option<Duration>,
    pub total: Duration,
    pub outcome: DispatchOutcome,
    pub location: DispatchLocation,
    pub owner_generation: Option<String>,
}

pub type DispatchHook = Arc<dyn Fn(&DispatchRecord) + Send + Sync + 'static>;

/// The prose (and JSON-RPC code) of the fail-closed owner-unavailable errors,
/// so an app's agents see the app's own vocabulary ("store service", "resident
/// store owner", the app's exact restart command) instead of generic library
/// wording. The message SHAPES are fixed — only the nouns and the remedy vary —
/// so hosts and tests can rely on the structure.
#[derive(Clone, Debug)]
pub struct OwnerProse {
    /// JSON-RPC error code for a refused mutation (server-error range).
    pub code: i64,
    /// Leading clause, e.g. "store service unavailable — write refused; no
    /// changes were made."
    pub prefix: String,
    /// What the owner is called, e.g. "resident store owner".
    pub owner_noun: String,
    /// The remedy clause without the trailing "and retry.", e.g.
    /// "Restart MyApp (or run `myapp owner`)".
    pub restart_hint: String,
}

impl Default for OwnerProse {
    fn default() -> Self {
        Self {
            code: OWNER_SERVICE_UNAVAILABLE,
            prefix: "resident owner unavailable — mutation refused; no changes were made."
                .to_string(),
            owner_noun: "resident owner".to_string(),
            restart_hint: "Restart the app owner process".to_string(),
        }
    }
}

impl OwnerProse {
    fn live_but_unreachable(&self) -> String {
        format!(
            "{} The {} is running but did not respond in time. Retry in a moment.",
            self.prefix, self.owner_noun
        )
    }

    fn reelected_unreachable(&self, error: &str) -> String {
        format!(
            "{} A fresh {} was elected but could not be reached ({error}). {} and retry.",
            self.prefix, self.owner_noun, self.restart_hint
        )
    }

    fn down(&self, error: &str) -> String {
        format!(
            "{} The {} is down and could not be re-elected ({error}). {} and retry.",
            self.prefix, self.owner_noun, self.restart_hint
        )
    }

    /// OWN-02: the app reported itself unhealthy more times than automatic
    /// retirement is allowed to answer for. Nothing infrastructure can do will
    /// fix this, so the message must not invite a retry that cannot work — it
    /// names the app's own diagnosis and hands the problem to a human.
    fn unhealthy_exhausted(
        &self,
        detail: Option<&str>,
        attempts: usize,
        window: std::time::Duration,
    ) -> String {
        let diagnosis = match detail {
            Some(detail) => format!(" It reports: {detail}."),
            None => String::new(),
        };
        format!(
            "{} The {} reports its own state unusable.{diagnosis} It has been replaced \
             automatically {attempts} time(s) in the last {} minute(s) and came back unhealthy, \
             so no further automatic replacement will be attempted. {}, and check the \
             application's own health before retrying.",
            self.prefix,
            self.owner_noun,
            (window.as_secs() / 60).max(1),
            self.restart_hint,
        )
    }

    /// FIX-169: request was delivered; the mutation may already be committed.
    /// Must not claim "write refused" and must not invite a blind retry.
    fn ambiguous_commit(&self, error: &str) -> String {
        format!(
            "write may have committed; verify before retrying. The {} accepted the request \
             but the response was not received ({error}). Confirm with a read before any \
             retry; reuse mutation_id when retrying creates. {}.",
            self.owner_noun, self.restart_hint
        )
    }
}

#[derive(Clone)]
pub struct ServerConfig {
    pub app_name: String,
    pub version: String,
    pub instructions: Option<String>,
    pub context: ToolContext,
    pub registry: ToolRegistry,
    pub mutation_hook: Option<MutationHook>,
    pub before_tool: Option<BeforeToolHook>,
    /// Optional completed-call observer. It receives timing/classification
    /// facts only; exporting, aggregation, and logging remain app concerns.
    pub dispatch_hook: Option<DispatchHook>,
    /// Optional client reply annotation. Configure on each client/session server,
    /// not a shared resident owner, when capturing session-specific state.
    pub tool_response_hook: Option<ToolResponseHook>,
    /// When present, the server answers `resources/list` and `resources/read`
    /// from this provider's enumerated set and advertises the `resources`
    /// capability. When absent both methods stay method-not-found.
    pub resources: Option<crate::resources::ResourceProvider>,
    /// When present, the stdio MCP process routes tool calls through the resident
    /// owner just like Ishoo. The owner process itself should build its
    /// `McpServer` without this field set, then pass `server.handle_line` to
    /// `sidecar::run_owner_server`.
    pub sidecar: Option<SidecarConfig>,
    /// When false, a failed owner election at startup runs the server WITHOUT
    /// an owner instead of exiting — the transport still initializes and
    /// advertises tools so the agent can explain the setup path (e.g. a
    /// user-scope registration opened in a brand-new repo with no app state
    /// yet). Keep true (the default) when app state exists, because writes
    /// require the resident single owner.
    pub sidecar_required: bool,
    /// When present, a stdio server without a resident owner moves to a newly
    /// installed version of its program. See [`ServerConfig::follow_upgrades`].
    pub upgrade: Option<crate::upgrade::Upgrade>,
    /// Strictly serial transport: handle each request to completion (response
    /// written) before consuming the next, with no dispatch threads. Required
    /// when tool handlers redirect process-global state — most notably
    /// [`crate::capture::capture_stdout`], whose stdout-fd redirect a
    /// concurrent response write would corrupt. Off by default (reads run
    /// concurrently, mutations FIFO).
    pub serial: bool,
    /// The vocabulary of the fail-closed owner-unavailable errors.
    pub owner_prose: OwnerProse,
    /// Which read tools get the `mcp_owner: unreachable` annotation when a read
    /// degrades to in-process handling because the owner did not answer.
    /// `None` = annotate every degraded read; `Some(names)` = only these tools
    /// (e.g. only the app's status/orientation tool).
    pub annotate_degraded_reads: Option<Vec<String>>,
    /// The `source` string inside the `mcp_owner` annotation.
    pub read_annotation_source: String,
    /// Env-var prefix for runtime overrides: `{PREFIX}_MCP_SHUTDOWN_DRAIN_MS`
    /// and `{PREFIX}_MCP_PARENT_WATCHDOG_MS`. Defaults to the app name
    /// uppercased with non-alphanumerics folded to `_`.
    pub env_prefix: String,
}

impl ServerConfig {
    pub fn new(
        app_name: impl Into<String>,
        version: impl Into<String>,
        workspace_root: impl Into<std::path::PathBuf>,
    ) -> Self {
        let app_name = app_name.into();
        Self {
            context: ToolContext::new(app_name.clone(), workspace_root),
            env_prefix: default_env_prefix(&app_name),
            app_name,
            version: version.into(),
            instructions: None,
            registry: ToolRegistry::new(),
            mutation_hook: None,
            before_tool: None,
            dispatch_hook: None,
            tool_response_hook: None,
            resources: None,
            sidecar: None,
            sidecar_required: true,
            upgrade: None,
            serial: false,
            owner_prose: OwnerProse::default(),
            annotate_degraded_reads: None,
            read_annotation_source: "mcp_product_infra_sidecar".to_string(),
        }
    }

    pub fn instructions(mut self, instructions: impl Into<String>) -> Self {
        self.instructions = Some(instructions.into());
        self
    }

    pub fn tool(mut self, tool: crate::types::ToolSpec) -> Self {
        self.registry.add(tool);
        self
    }

    pub fn mutation_hook(
        mut self,
        hook: impl Fn(&ToolContext, &str, &mut Value) -> Result<(), String> + Send + Sync + 'static,
    ) -> Self {
        self.mutation_hook = Some(Arc::new(hook));
        self
    }

    /// Move to a newly installed version of the program while the session stays
    /// open. Between two requests the server checks that the new program starts
    /// and then becomes it: the process id and the pipes stay, requests already
    /// sent are answered by the new version, and the client is told that the
    /// tool list changed. State kept in memory starts over.
    ///
    /// Unix only; on Windows the server stays on the version it was started
    /// with. A server with a [`SidecarConfig`] ignores it, because its resident
    /// owner already follows the installed build.
    pub fn follow_upgrades(mut self, upgrade: crate::upgrade::Upgrade) -> Self {
        self.upgrade = Some(upgrade);
        self
    }

    /// Serve `resources/list`/`resources/read` from this provider's enumerated
    /// set (a closed set — no arbitrary-path reads) and advertise the
    /// `resources` capability.
    pub fn resources(
        mut self,
        provider: impl Fn(&ToolContext) -> Vec<crate::resources::ResourceEntry> + Send + Sync + 'static,
    ) -> Self {
        self.resources = Some(Arc::new(provider));
        self
    }

    /// Run a hook before every known tool's handler; an `Err` short-circuits
    /// the call. See [`BeforeToolHook`].
    pub fn before_tool(
        mut self,
        hook: impl Fn(&ToolContext, &str, &Value) -> Result<(), crate::types::ToolError>
            + Send
            + Sync
            + 'static,
    ) -> Self {
        self.before_tool = Some(Arc::new(hook));
        self
    }

    /// Observe each completed, known `tools/call` without changing its result.
    pub fn on_dispatch(mut self, hook: impl Fn(&DispatchRecord) + Send + Sync + 'static) -> Self {
        self.dispatch_hook = Some(Arc::new(hook));
        self
    }

    /// Annotate each named, request-shaped `tools/call` reply once, after local
    /// or resident-owner dispatch, including typed errors. Notifications and
    /// other methods do not invoke the hook. Arguments are the original wire
    /// value, or `null` if absent. The frame contains the completed result.
    ///
    /// Configure this on the client/session server, not a shared resident owner,
    /// for session-specific state. A hook panic preserves the original response
    /// byte-for-byte; it cannot replace an already committed result with an error.
    /// Without a hook, existing response bytes remain unchanged.
    pub fn tool_response_hook(
        mut self,
        hook: impl Fn(&ToolContext, &str, &Value, &mut Value) + Send + Sync + 'static,
    ) -> Self {
        self.tool_response_hook = Some(Arc::new(hook));
        self
    }

    /// Route MCP tool calls through a resident owner process. This is the
    /// zero-regression extraction of Ishoo's `mcp` -> `mcp-owner` split.
    pub fn sidecar(mut self, config: SidecarConfig) -> Self {
        self.sidecar = Some(config);
        self
    }

    /// Run the transport strictly serially. See the `serial` field.
    pub fn serial(mut self) -> Self {
        self.serial = true;
        self
    }

    /// Tolerate a failed owner election at startup (run ownerless) instead of
    /// exiting. See `sidecar_required`.
    pub fn sidecar_optional(mut self) -> Self {
        self.sidecar_required = false;
        self
    }

    pub fn owner_prose(mut self, prose: OwnerProse) -> Self {
        self.owner_prose = prose;
        self
    }

    /// Annotate only these read tools when a read degrades past an unreachable
    /// owner (default: all degraded reads are annotated).
    pub fn annotate_degraded_reads(
        mut self,
        tools: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.annotate_degraded_reads = Some(tools.into_iter().map(Into::into).collect());
        self
    }

    pub fn read_annotation_source(mut self, source: impl Into<String>) -> Self {
        self.read_annotation_source = source.into();
        self
    }

    pub fn env_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.env_prefix = prefix.into();
        self
    }
}

fn default_env_prefix(app_name: &str) -> String {
    let folded: String = app_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect();
    if folded.is_empty() {
        "MCP_PRODUCT_INFRA".to_string()
    } else {
        folded
    }
}

#[derive(Clone)]
pub struct McpServer {
    config: Arc<ServerConfig>,
}

impl McpServer {
    pub fn new(config: ServerConfig) -> Self {
        Self {
            config: Arc::new(config),
        }
    }

    /// Run a newline-delimited stdio JSON-RPC MCP server until stdin closes or the
    /// parent process disappears.
    pub fn run_stdio(self) -> i32 {
        let owner = match &self.config.sidecar {
            Some(config) => match sidecar::ensure_owner_process(config) {
                Ok(endpoint) => Some(endpoint),
                Err(error) if !self.config.sidecar_required => {
                    // Fail open by explicit opt-in only: the transport still
                    // initializes and advertises tools so the agent can explain
                    // the setup path; tool calls run in-process.
                    eprintln!(
                        "{} mcp: running without a resident owner ({error})",
                        self.config.app_name
                    );
                    None
                }
                Err(error) => {
                    eprintln!("{} mcp error: {error}", self.config.app_name);
                    return 1;
                }
            },
            None => None,
        };

        let (events_tx, events_rx) = mpsc::channel();
        #[cfg(unix)]
        let mut switch = self
            .config
            .upgrade
            .clone()
            .filter(|_| self.config.sidecar.is_none())
            .map(Switch::new);
        #[cfg(not(unix))]
        let mut switch: Option<Switch> = None;
        #[cfg(unix)]
        match &switch {
            Some(switch) => {
                switch.input().read_into(events_tx.clone());
                switch.watch(events_tx.clone());
            }
            None => spawn_stdin_reader(events_tx.clone()),
        }
        #[cfg(not(unix))]
        spawn_stdin_reader(events_tx.clone());
        spawn_parent_watchdog(&self.config.env_prefix, events_tx.clone());

        let stdout = io::stdout();
        let mut out = stdout.lock();
        self.run_event_loop(events_tx, events_rx, owner, switch.as_mut(), &mut out)
    }

    /// The transport event loop behind `run_stdio`, driven by injected event
    /// channels and an injected writer so tests can observe real ordering.
    fn run_event_loop(
        &self,
        events_tx: mpsc::Sender<ServerEvent>,
        events_rx: mpsc::Receiver<ServerEvent>,
        owner: Option<OwnerEndpoint>,
        #[cfg_attr(not(unix), allow(unused))] mut switch: Option<&mut Switch>,
        out: &mut impl Write,
    ) -> i32 {
        #[cfg(unix)]
        if switch.as_ref().is_some_and(|switch| switch.announce) {
            let _ = writeln!(out, "{TOOLS_CHANGED}").and_then(|()| out.flush());
        }
        // Serial mode: no dispatch threads exist at all — each request is
        // handled to completion (response written) on this thread before the
        // next event is consumed. Required for stdout-capture handlers (see
        // `capture`): the fd redirect is process-global, so a response write
        // must never overlap a running handler.
        let dispatch = if self.config.serial {
            drop(events_tx);
            None
        } else {
            Some(Dispatch::new(self.clone(), events_tx, owner.clone()))
        };
        let mut active_requests = 0usize;
        let mut input_closed = false;
        let mut shutdown_deadline: Option<Instant> = None;
        // Taken from the channel by a switch that did not happen.
        let mut held: VecDeque<ServerEvent> = VecDeque::new();

        loop {
            let event = match shutdown_deadline {
                _ if !held.is_empty() => held.pop_front().expect("not empty"),
                Some(deadline) => {
                    let now = Instant::now();
                    if now >= deadline {
                        break;
                    }
                    match events_rx.recv_timeout(deadline.saturating_duration_since(now)) {
                        Ok(event) => event,
                        Err(
                            mpsc::RecvTimeoutError::Timeout | mpsc::RecvTimeoutError::Disconnected,
                        ) => break,
                    }
                }
                None => match events_rx.recv() {
                    Ok(event) => event,
                    Err(_) => break,
                },
            };

            #[cfg(unix)]
            if let Some(switch) = switch.as_deref_mut() {
                let idle = active_requests == 0 && !input_closed && held.is_empty();
                let asked = matches!(event, ServerEvent::Line(_) | ServerEvent::ProgramReplaced);
                if idle && asked && switch.due() {
                    // Returns only when this stays the running version.
                    held.extend(switch.go(|| {
                        let mut waiting = vec![event];
                        waiting.extend(events_rx.try_iter());
                        waiting
                    }));
                    continue;
                }
            }

            match event {
                ServerEvent::ProgramReplaced => {}
                ServerEvent::Line(line) => {
                    if line.trim().is_empty() {
                        continue;
                    }
                    match &dispatch {
                        Some(dispatch) => {
                            active_requests += 1;
                            dispatch.dispatch(line);
                        }
                        None => {
                            if let Some(response) =
                                handle_line_contained(self, &line, owner.as_ref())
                            {
                                if writeln!(out, "{response}").is_err() || out.flush().is_err() {
                                    break;
                                }
                            }
                        }
                    }
                }
                ServerEvent::InputClosed => {
                    input_closed = true;
                    if active_requests == 0 {
                        break;
                    }
                    shutdown_deadline =
                        Some(Instant::now() + shutdown_drain(&self.config.env_prefix));
                }
                ServerEvent::ParentGone => break,
                ServerEvent::Completed(response) => {
                    active_requests = active_requests.saturating_sub(1);
                    if let Some(response) = response {
                        if writeln!(out, "{response}").is_err() || out.flush().is_err() {
                            break;
                        }
                    }
                    if input_closed && active_requests == 0 {
                        break;
                    }
                }
            }
        }
        0
    }

    /// Handle one JSON-RPC frame, routing tool calls through `owner` when
    /// present, with the full fail-closed mutation recovery. Exposed for
    /// app-level owner-recovery tests and custom transports; `run_stdio` uses
    /// exactly this path.
    pub fn handle_line_with_owner(
        &self,
        line: &str,
        owner: Option<&OwnerEndpoint>,
    ) -> Option<String> {
        self.handle_line_maybe_remote(line, owner)
    }

    /// Handle one JSON-RPC frame in-process, then annotate the client's completed
    /// tool reply if configured. Resident owners should omit the client hook.
    pub fn handle_line(&self, line: &str) -> Option<String> {
        self.annotate_tool_response(line, self.handle_line_local_raw(line))
    }

    fn handle_line_local_raw(&self, line: &str) -> Option<String> {
        let message: Value = match serde_json::from_str(line) {
            Ok(value) => value,
            Err(error) => {
                return Some(error_frame_kinded(
                    Value::Null,
                    PARSE_ERROR,
                    &format!("Parse error: {error}"),
                    Some(kinds::INVALID_INPUT),
                    None,
                ))
            }
        };

        let is_request = message.get("id").is_some();
        let id = message.get("id").cloned().unwrap_or(Value::Null);
        let method = match message.get("method").and_then(Value::as_str) {
            Some(method) => method,
            None => {
                return is_request.then(|| {
                    error_frame_kinded(
                        id,
                        INVALID_REQUEST,
                        "Invalid Request: missing method",
                        Some(kinds::INVALID_INPUT),
                        None,
                    )
                })
            }
        };

        let modern = match self.modern_request(&message, method) {
            Ok(modern) => modern,
            Err(response) => return is_request.then_some(response),
        };

        let response = match method {
            // FIX-02: a frame with no `id` key is a JSON-RPC notification — it
            // must never receive a response, and a notification-shaped
            // tools/call must never execute a tool. (An explicit `id: null`
            // still counts as request-shaped; that handling is unchanged.)
            _ if !is_request => None,
            "initialize" if !modern => Some(result_frame(id, self.initialize_result(&message))),
            "server/discover" => Some(result_frame(id, self.discover_result())),
            "tools/list" => Some(result_frame(id, self.config.registry.tools_list_result())),
            "tools/call" => Some(self.tools_call(id, &message)),
            "resources/list" if self.config.resources.is_some() => {
                let provider = self.config.resources.as_ref().expect("checked above");
                Some(result_frame(
                    id,
                    crate::resources::list(provider, &self.config.context),
                ))
            }
            "resources/read" if self.config.resources.is_some() => {
                Some(self.resources_read(id, &message))
            }
            "ping" => Some(result_frame(id, json!({}))),
            // BUSY-01: what is running right now, and for how long. Routed
            // through the same handler the resident owner serves, so an agent
            // asking a busy owner "are you working or wedged?" gets a fact.
            "activity/list" => Some(result_frame(
                id,
                json!({ "activities": crate::activity::snapshot() }),
            )),
            // DEC-05: notifications/cancelled records only that the client has
            // lost interest. Dispatch owns no handler cancel token, so a
            // running mutation continues to its safe completion point. Like
            // every JSON-RPC notification, cancelled and unknown notification
            // methods produce no response frame.
            _ if method.starts_with("notifications/") => None,
            _ => is_request.then(|| {
                error_frame_kinded(
                    id,
                    METHOD_NOT_FOUND,
                    &format!("Method not found: {method}"),
                    Some(kinds::INVALID_INPUT),
                    Some(&json!({ "method": method })),
                )
            }),
        };

        if modern {
            response.map(|frame| {
                modernize_result_frame(
                    &frame,
                    &self.config.app_name,
                    &self.config.version,
                    matches!(method, "server/discover" | "tools/list" | "resources/list"),
                )
            })
        } else {
            response
        }
    }

    fn handle_line_maybe_remote(
        &self,
        line: &str,
        owner: Option<&OwnerEndpoint>,
    ) -> Option<String> {
        self.annotate_tool_response(line, self.handle_line_remote_raw(line, owner))
    }

    fn annotate_tool_response(&self, line: &str, reply: Option<String>) -> Option<String> {
        let Some(hook) = &self.config.tool_response_hook else {
            return reply;
        };
        let raw = reply?;
        let Ok(message) = serde_json::from_str::<Value>(line) else {
            return Some(raw);
        };
        if message.get("method").and_then(Value::as_str) != Some("tools/call")
            || message.get("id").is_none()
        {
            return Some(raw);
        }
        let Some(name) = message.pointer("/params/name").and_then(Value::as_str) else {
            return Some(raw);
        };
        let arguments = message.pointer("/params/arguments").unwrap_or(&Value::Null);
        let Ok(mut frame) = serde_json::from_str::<Value>(&raw) else {
            return Some(raw);
        };
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            hook(&self.config.context, name, arguments, &mut frame);
        }));
        if outcome.is_err() {
            Some(raw)
        } else {
            Some(frame.to_string())
        }
    }

    fn handle_line_remote_raw(&self, line: &str, owner: Option<&OwnerEndpoint>) -> Option<String> {
        // FIX-02: only request-shaped tools/call frames are forwarded — a
        // notification-shaped one is dropped locally (no response, no
        // execution), never sent to the resident owner whose reply the
        // transport would otherwise wait on.
        let Some(owner) = owner.filter(|_| line_calls_tool(line) && line_is_request(line)) else {
            return self.handle_line_local_raw(line);
        };
        let Some(sidecar_config) = self.config.sidecar.as_ref() else {
            return self.handle_line_local_raw(line);
        };

        let prose = &self.config.owner_prose;

        // OWN-02 / DEC-06: before using the resident owner, honor the app's own
        // verdict on whether it can serve. An owner its health hook reports
        // unhealthy is retired here — drained, bounded, and reported — so a
        // wedge that used to halt an agent until a human killed the process
        // instead costs one replacement and the call proceeds. Nothing else may
        // trigger this: a handler error, a refusal, or a transport failure
        // reaches the paths below unchanged (DEC-03).
        let health = sidecar::enforce_owner_health(sidecar_config, owner);
        let owner = match &health {
            sidecar::OwnerHealthAction::Proceed => owner,
            sidecar::OwnerHealthAction::Retired {
                replacement,
                retired,
            } => {
                eprintln!(
                    "{} mcp: retired unhealthy resident owner ({retired}); \
                     replacement generation {}",
                    self.config.app_name, replacement.generation
                );
                replacement
            }
            // The bound is spent: the app has been unhealthy repeatedly, so
            // replacing the process again would be a restart loop, not a
            // recovery. Stop, and say so in terms a human can act on — this is
            // the one honest answer left, and it is still far better than the
            // silent halt it replaces.
            sidecar::OwnerHealthAction::Exhausted {
                unhealthy,
                attempts,
                window,
            } => {
                eprintln!(
                    "{} mcp: resident owner unhealthy ({unhealthy}); \
                     {attempts} automatic retirements in the last {}s — not retrying",
                    self.config.app_name,
                    window.as_secs()
                );
                return Some(error_frame_kinded(
                    request_id(line),
                    prose.code,
                    &prose.unhealthy_exhausted(unhealthy.detail.as_deref(), *attempts, *window),
                    Some(kinds::OWNER_UNHEALTHY),
                    Some(&json!({ "retry_safe": false })),
                ));
            }
            sidecar::OwnerHealthAction::ReplacementFailed { unhealthy, error } => {
                eprintln!(
                    "{} mcp: resident owner unhealthy ({unhealthy}); \
                     no replacement could be elected: {error}",
                    self.config.app_name
                );
                return Some(error_frame_kinded(
                    request_id(line),
                    prose.code,
                    &prose.down(error),
                    Some(kinds::OWNER_UNHEALTHY),
                    Some(&json!({ "retry_safe": true })),
                ));
            }
        };

        match sidecar::send_line(owner, line) {
            Ok(response) => response,
            // FIX-169: the request left the client; the owner may already have
            // committed. Do NOT recover/re-send (that double-applies), and do NOT
            // claim "write refused". Tell the agent to verify before retrying.
            Err(error) if self.line_calls_mutating_tool(line) && error.may_have_committed() => {
                Some(error_frame_kinded(
                    request_id(line),
                    prose.code,
                    &prose.ambiguous_commit(error.message()),
                    Some(kinds::OUTCOME_UNKNOWN),
                    Some(&json!({ "retry_safe": false })),
                ))
            }
            // The resident owner is unreachable before delivery. A mutation must
            // NEVER fall back to an in-process write while a *live* owner exists
            // (the second-writer hole). But a *dead* owner must not wedge every
            // write forever, and we must never claim a recovery that did not
            // happen. So re-elect: only when the owner is truly gone is the stale
            // registration cleared and a fresh resident writer spawned, then the
            // write is retried once. If re-election or the retry fails, refuse
            // with an honest, actionable remedy — never a false "restarts
            // automatically".
            Err(_) if self.line_calls_mutating_tool(line) => {
                match sidecar::recover_owner(sidecar_config, owner) {
                    OwnerRecovery::Reelected(fresh) => match sidecar::send_line(&fresh, line) {
                        Ok(response) => response,
                        Err(error) if error.may_have_committed() => Some(error_frame_kinded(
                            request_id(line),
                            prose.code,
                            &prose.ambiguous_commit(error.message()),
                            Some(kinds::OUTCOME_UNKNOWN),
                            Some(&json!({ "retry_safe": false })),
                        )),
                        Err(error) => Some(error_frame_kinded(
                            request_id(line),
                            prose.code,
                            &prose.reelected_unreachable(error.message()),
                            Some(kinds::TRANSPORT_FAILURE),
                            Some(&json!({ "retry_safe": true })),
                        )),
                    },
                    OwnerRecovery::LiveButUnreachable => Some(error_frame_kinded(
                        request_id(line),
                        prose.code,
                        &prose.live_but_unreachable(),
                        Some(kinds::OWNER_UNHEALTHY),
                        Some(&json!({ "retry_safe": true })),
                    )),
                    OwnerRecovery::Down(error) => Some(error_frame_kinded(
                        request_id(line),
                        prose.code,
                        &prose.down(&error),
                        Some(kinds::OWNER_UNHEALTHY),
                        Some(&json!({ "retry_safe": true })),
                    )),
                }
            }
            // A read MAY degrade gracefully, but first re-attach if the cached
            // endpoint belongs to a dead owner that has already been replaced.
            // Otherwise a long-lived stdio server would keep dialing its startup
            // endpoint forever even though the registered replacement is healthy.
            // `recover_owner` still refuses to create a rival while the old PID
            // is alive, so this uses the same single-writer safety rule as the
            // mutation recovery path.
            Err(error) => {
                if let OwnerRecovery::Reelected(fresh) =
                    sidecar::recover_owner(sidecar_config, owner)
                {
                    match sidecar::send_line(&fresh, line) {
                        Ok(response) => return response,
                        Err(retry_error) => {
                            return self.degraded_read_response(line, retry_error.message());
                        }
                    }
                }
                self.degraded_read_response(line, error.message())
            }
        }
    }

    fn degraded_read_response(&self, line: &str, error: &str) -> Option<String> {
        let annotate = match &self.config.annotate_degraded_reads {
            None => true,
            Some(tools) => tools.iter().any(|tool| line_calls_tool_named(line, tool)),
        };
        if annotate {
            annotate_read_owner_unreachable(
                self.handle_line_local_raw(line),
                error,
                &self.config.read_annotation_source,
            )
        } else {
            self.handle_line_local_raw(line)
        }
    }

    /// Dispatch a `resources/read`: require a `uri` param and serve it from the
    /// provider's enumerated set, mapping an unknown/unreadable uri to an
    /// invalid-params error.
    fn resources_read(&self, id: Value, message: &Value) -> String {
        let Some(provider) = self.config.resources.as_ref() else {
            return error_frame_kinded(
                id,
                METHOD_NOT_FOUND,
                "Method not found: resources/read",
                Some(kinds::INVALID_INPUT),
                None,
            );
        };
        let uri = message
            .get("params")
            .and_then(|params| params.get("uri"))
            .and_then(Value::as_str);
        let uri = match uri {
            Some(uri) if !uri.trim().is_empty() => uri,
            _ => {
                return error_frame_kinded(
                    id,
                    INVALID_PARAMS,
                    "Missing resource uri in params",
                    Some(kinds::INVALID_INPUT),
                    None,
                )
            }
        };
        match crate::resources::read(provider, &self.config.context, uri) {
            Ok(value) => result_frame(id, value),
            // Deliberately untagged: a provider returns an opaque string, so
            // this could be a bad URI, a missing dependency, or a provider
            // defect. Guessing `invalid_input` would blame the caller for a
            // failure the library cannot classify (ERR-01 review).
            Err(message) => error_frame(id, INVALID_PARAMS, &message),
        }
    }

    fn initialize_result(&self, message: &Value) -> Value {
        let protocol_version = message
            .get("params")
            .and_then(|params| params.get("protocolVersion"))
            .and_then(Value::as_str)
            .unwrap_or(DEFAULT_PROTOCOL_VERSION);

        let mut capabilities = json!({ "tools": {} });
        if cfg!(unix) && self.config.upgrade.is_some() {
            capabilities["tools"]["listChanged"] = json!(true);
        }
        if self.config.resources.is_some() {
            capabilities["resources"] = json!({});
        }
        let mut result = json!({
            "protocolVersion": protocol_version,
            "capabilities": capabilities,
            "serverInfo": {
                "name": self.config.app_name.clone(),
                "version": self.config.version.clone(),
            }
        });
        if let Some(instructions) = &self.config.instructions {
            result["instructions"] = Value::String(instructions.clone());
        }
        result
    }

    fn modern_request(&self, message: &Value, method: &str) -> Result<bool, String> {
        let metadata = message.get("params").and_then(|params| params.get("_meta"));
        let has_modern_key = metadata.is_some_and(|metadata| {
            metadata
                .get("io.modelcontextprotocol/protocolVersion")
                .is_some()
                || metadata.get("io.modelcontextprotocol/clientInfo").is_some()
                || metadata
                    .get("io.modelcontextprotocol/clientCapabilities")
                    .is_some()
        });
        let modern = method == "server/discover" || has_modern_key;
        if !modern {
            return Ok(false);
        }

        let id = message.get("id").cloned().unwrap_or(Value::Null);
        let Some(metadata) = metadata.and_then(Value::as_object) else {
            return Err(error_frame(
                id,
                INVALID_PARAMS,
                "Missing modern request metadata",
            ));
        };
        let Some(requested) = metadata
            .get("io.modelcontextprotocol/protocolVersion")
            .and_then(Value::as_str)
        else {
            return Err(error_frame(
                id,
                INVALID_PARAMS,
                "Missing io.modelcontextprotocol/protocolVersion",
            ));
        };
        if requested != STATELESS_PROTOCOL_VERSION {
            return Err(error_frame_kinded(
                id,
                UNSUPPORTED_PROTOCOL_VERSION,
                "Unsupported protocol version",
                None,
                Some(&json!({
                    "supported": SUPPORTED_PROTOCOL_VERSIONS,
                    "requested": requested,
                })),
            ));
        }
        if !metadata
            .get("io.modelcontextprotocol/clientCapabilities")
            .is_some_and(Value::is_object)
        {
            return Err(error_frame(
                id,
                INVALID_PARAMS,
                "Missing io.modelcontextprotocol/clientCapabilities",
            ));
        }
        if let Some(client_info) = metadata.get("io.modelcontextprotocol/clientInfo") {
            let valid = client_info.as_object().is_some_and(|client_info| {
                client_info.get("name").is_some_and(Value::is_string)
                    && client_info.get("version").is_some_and(Value::is_string)
            });
            if !valid {
                return Err(error_frame(
                    id,
                    INVALID_PARAMS,
                    "Invalid io.modelcontextprotocol/clientInfo",
                ));
            }
        }
        Ok(true)
    }

    fn discover_result(&self) -> Value {
        let mut capabilities = json!({ "tools": {} });
        if self.config.resources.is_some() {
            capabilities["resources"] = json!({});
        }
        let mut result = json!({
            "supportedVersions": SUPPORTED_PROTOCOL_VERSIONS,
            "capabilities": capabilities,
        });
        if let Some(instructions) = &self.config.instructions {
            result["instructions"] = Value::String(instructions.clone());
        }
        result
    }

    fn tools_call(&self, id: Value, message: &Value) -> String {
        let params = message.get("params");
        let name = match params.and_then(|p| p.get("name")).and_then(Value::as_str) {
            Some(name) => name,
            None => {
                return error_frame_kinded(
                    id,
                    INVALID_PARAMS,
                    "Missing tool name in params",
                    Some(kinds::INVALID_INPUT),
                    None,
                )
            }
        };
        let tool = match self.config.registry.get(name) {
            Some(tool) => tool.clone(),
            None => {
                return error_frame_kinded(
                    id,
                    INVALID_PARAMS,
                    &format!("Unknown tool: {name}"),
                    Some(kinds::INVALID_INPUT),
                    Some(&json!({ "tool": name })),
                )
            }
        };
        let args = params
            .and_then(|p| p.get("arguments"))
            .cloned()
            .unwrap_or_else(|| json!({}));

        // BUSY-01: register the call for the duration of the handler, so a slow
        // one is visible as running work rather than silence. The lease releases
        // on Drop — including the panic path caught just below.
        let activity_label = format!("{name} (tools/call)");
        let _activity = match tool.execution_policy(&args) {
            ExecutionPolicy::Lane(lane) => crate::activity::begin_in_lane(activity_label, lane),
            ExecutionPolicy::Concurrent | ExecutionPolicy::Serialized => {
                crate::activity::begin(activity_label)
            }
        };

        // A panic in a handler must not take down the long-running server (or,
        // worse, silently kill the FIFO mutation worker). Contain it here and
        // surface it as a JSON-RPC internal error naming the tool.
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if let Some(hook) = &self.config.before_tool {
                hook(&self.config.context, name, &args)?;
            }
            (tool.handler)(&self.config.context, &args)
        }));
        let handled = match outcome {
            Ok(handled) => handled,
            Err(payload) => {
                return error_frame_kinded(
                    id,
                    INTERNAL_ERROR,
                    &format!(
                        "Tool '{name}' panicked while executing: {}",
                        crate::types::panic_message(payload.as_ref())
                    ),
                    Some(kinds::INTERNAL),
                    Some(&json!({ "tool": name })),
                )
            }
        };
        match handled {
            Ok(mut value) => {
                if tool.mutation.mutates(&args) {
                    if let Some(hook) = &self.config.mutation_hook {
                        if let Err(error) = hook(&self.config.context, name, &mut value) {
                            attach_mutation_warning(&mut value, error);
                        }
                    }
                }
                result_frame(id, tool_ok(value))
            }
            Err(error) => crate::response::error_frame_for(id, &error),
        }
    }

    fn line_calls_mutating_tool(&self, line: &str) -> bool {
        let Ok(message) = serde_json::from_str::<Value>(line) else {
            return false;
        };
        if message.get("method").and_then(Value::as_str) != Some("tools/call") {
            return false;
        }
        let Some(name) = message
            .get("params")
            .and_then(|p| p.get("name"))
            .and_then(Value::as_str)
        else {
            return false;
        };
        let args = message
            .get("params")
            .and_then(|p| p.get("arguments"))
            .cloned()
            .unwrap_or(Value::Null);
        self.config.registry.mutates(name, &args)
    }

    fn line_execution_policy(&self, line: &str) -> ExecutionPolicy {
        let Ok(message) = serde_json::from_str::<Value>(line) else {
            return ExecutionPolicy::Concurrent;
        };
        if message.get("method").and_then(Value::as_str) != Some("tools/call") {
            return ExecutionPolicy::Concurrent;
        }
        let Some(name) = message
            .get("params")
            .and_then(|p| p.get("name"))
            .and_then(Value::as_str)
        else {
            return ExecutionPolicy::Concurrent;
        };
        let args = message
            .get("params")
            .and_then(|p| p.get("arguments"))
            .cloned()
            .unwrap_or(Value::Null);
        self.config.registry.execution_policy(name, &args)
    }

    fn dispatch_tool(&self, line: &str, execution: ExecutionPolicy) -> Option<DispatchTool> {
        let message = serde_json::from_str::<Value>(line).ok()?;
        if message.get("method").and_then(Value::as_str) != Some("tools/call")
            || message.get("id").is_none()
        {
            return None;
        }
        let name = message.get("params")?.get("name")?.as_str()?;
        let args = message
            .get("params")
            .and_then(|params| params.get("arguments"))
            .cloned()
            .unwrap_or(Value::Null);
        self.config.registry.get(name)?;
        Some(DispatchTool {
            name: name.to_owned(),
            mutating: self.config.registry.mutates(name, &args),
            execution,
        })
    }
}

fn request_id(line: &str) -> Value {
    serde_json::from_str::<Value>(line)
        .ok()
        .and_then(|message| message.get("id").cloned())
        .unwrap_or(Value::Null)
}

/// FIX-02: whether the frame carries an `id` key at all (request-shaped, even
/// when the id is null). A frame without one is a notification and is handled
/// locally, where dispatch drops it without a response.
fn line_is_request(line: &str) -> bool {
    serde_json::from_str::<Value>(line)
        .ok()
        .map(|message| message.get("id").is_some())
        .unwrap_or(false)
}

fn line_calls_tool(line: &str) -> bool {
    serde_json::from_str::<Value>(line)
        .ok()
        .and_then(|message| {
            message
                .get("method")
                .and_then(Value::as_str)
                .map(|method| method == "tools/call")
        })
        .unwrap_or(false)
}

fn line_calls_tool_named(line: &str, expected: &str) -> bool {
    serde_json::from_str::<Value>(line)
        .ok()
        .and_then(|message| {
            if message.get("method").and_then(Value::as_str) != Some("tools/call") {
                return None;
            }
            message
                .get("params")
                .and_then(|params| params.get("name"))
                .and_then(Value::as_str)
                .map(|name| name == expected)
        })
        .unwrap_or(false)
}

fn annotate_read_owner_unreachable(
    response: Option<String>,
    error: &str,
    source: &str,
) -> Option<String> {
    let raw = response?;
    let Ok(mut frame) = serde_json::from_str::<Value>(&raw) else {
        return Some(raw);
    };
    let Some(structured) = frame
        .get_mut("result")
        .and_then(|result| result.get_mut("structuredContent"))
        .and_then(Value::as_object_mut)
    else {
        return Some(raw);
    };

    structured.insert(
        "mcp_owner".to_string(),
        json!({
            "state": "unreachable",
            "source": source,
            "error": error,
            "write_behavior": "fail_closed_or_reattach",
            "system_action": "next_mutation_recovers_if_owner_is_dead"
        }),
    );
    let structured_text = serde_json::to_string_pretty(&Value::Object(structured.clone())).ok();
    if let Some(content) = frame
        .get_mut("result")
        .and_then(|result| result.get_mut("content"))
        .and_then(Value::as_array_mut)
        .and_then(|items| items.first_mut())
        .and_then(Value::as_object_mut)
    {
        if let Some(text) = structured_text {
            content.insert("text".to_string(), Value::String(text));
        }
    }
    Some(frame.to_string())
}

fn attach_mutation_warning(value: &mut Value, warning: String) {
    match value {
        Value::Object(map) => {
            map.insert(
                "mutation_warning".to_string(),
                json!({
                    "state": "failed_after_success",
                    "reason": warning,
                    "recovery": "The tool handler completed. Do not blindly retry unless your app-level result says the operation is idempotent."
                }),
            );
        }
        other => {
            let original = other.take();
            *other = json!({
                "value": original,
                "mutation_warning": {
                    "state": "failed_after_success",
                    "reason": warning
                }
            });
        }
    }
}

/// Runtime events of the stdio loop. `#[doc(hidden)]`-public so apps porting
/// their MCP regression suites can drive `Dispatch` directly and assert on the
/// completions it emits; not part of the stability contract.
#[doc(hidden)]
#[derive(Debug)]
pub enum ServerEvent {
    /// Another build of the program is installed.
    ProgramReplaced,
    Line(String),
    InputClosed,
    ParentGone,
    Completed(Option<String>),
}

/// Routes each request to the path that keeps the control surface correct:
/// calls use their independent [`ExecutionPolicy`]: the compatibility default
/// sends mutations to one ordered worker and spawns reads concurrently, while
/// named lanes serialize only the tools that share that lane.
/// `#[doc(hidden)]`-public for app regression suites.
#[doc(hidden)]
pub struct Dispatch {
    server: McpServer,
    events_tx: mpsc::Sender<ServerEvent>,
    mutations_tx: mpsc::Sender<QueuedDispatch>,
    lanes: Mutex<HashMap<String, mpsc::Sender<QueuedDispatch>>>,
    owner: Option<OwnerEndpoint>,
}

struct QueuedDispatch {
    line: String,
    queued_at: Instant,
    tool: Option<DispatchTool>,
}

struct DispatchTool {
    name: String,
    mutating: bool,
    execution: ExecutionPolicy,
}

impl Dispatch {
    pub fn new(
        server: McpServer,
        events_tx: mpsc::Sender<ServerEvent>,
        owner: Option<OwnerEndpoint>,
    ) -> Self {
        let (mutations_tx, mutations_rx) = mpsc::channel::<QueuedDispatch>();
        let worker_server = server.clone();
        let worker_events = events_tx.clone();
        let worker_owner = owner.clone();
        thread::spawn(move || {
            for queued in mutations_rx {
                let response = handle_queued(&worker_server, queued, worker_owner.as_ref());
                let _ = worker_events.send(ServerEvent::Completed(response));
            }
        });
        Self {
            server,
            events_tx,
            mutations_tx,
            lanes: Mutex::new(HashMap::new()),
            owner,
        }
    }

    pub fn dispatch(&self, line: String) {
        let execution = self.server.line_execution_policy(&line);
        let queued = QueuedDispatch {
            tool: self.server.dispatch_tool(&line, execution.clone()),
            line,
            queued_at: Instant::now(),
        };
        match execution {
            ExecutionPolicy::Serialized => {
                let _ = self.mutations_tx.send(queued);
            }
            ExecutionPolicy::Lane(lane) => {
                let sender = self.lane_sender(lane);
                let _ = sender.send(queued);
            }
            ExecutionPolicy::Concurrent => {
                let server = self.server.clone();
                let tx = self.events_tx.clone();
                let owner = self.owner.clone();
                thread::spawn(move || {
                    let response = handle_queued(&server, queued, owner.as_ref());
                    let _ = tx.send(ServerEvent::Completed(response));
                });
            }
        }
    }

    fn lane_sender(&self, lane: String) -> mpsc::Sender<QueuedDispatch> {
        let mut lanes = self
            .lanes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(sender) = lanes.get(&lane) {
            return sender.clone();
        }

        let (tx, rx) = mpsc::channel::<QueuedDispatch>();
        let server = self.server.clone();
        let events = self.events_tx.clone();
        let owner = self.owner.clone();
        thread::spawn(move || {
            for queued in rx {
                let response = handle_queued(&server, queued, owner.as_ref());
                let _ = events.send(ServerEvent::Completed(response));
            }
        });
        lanes.insert(lane, tx.clone());
        tx
    }
}

fn handle_queued(
    server: &McpServer,
    queued: QueuedDispatch,
    owner: Option<&OwnerEndpoint>,
) -> Option<String> {
    let started_at = Instant::now();
    let queue_wait = started_at.saturating_duration_since(queued.queued_at);
    let response = handle_line_contained(server, &queued.line, owner);
    let finished_at = Instant::now();

    if let (Some(hook), Some(tool)) = (&server.config.dispatch_hook, queued.tool) {
        let execution_time = finished_at.saturating_duration_since(started_at);
        let remote = owner.is_some() && server.config.sidecar.is_some();
        hook(&DispatchRecord {
            tool_name: tool.name,
            mutating: tool.mutating,
            execution: tool.execution,
            queue_wait,
            handler_duration: (!remote).then_some(execution_time),
            owner_round_trip: remote.then_some(execution_time),
            total: finished_at.saturating_duration_since(queued.queued_at),
            outcome: dispatch_outcome(response.as_deref()),
            location: if remote {
                DispatchLocation::ResidentOwner
            } else {
                DispatchLocation::Local
            },
            owner_generation: owner.map(|endpoint| endpoint.generation.clone()),
        });
    }
    response
}

fn dispatch_outcome(response: Option<&str>) -> DispatchOutcome {
    let parsed = response.and_then(|raw| serde_json::from_str::<Value>(raw).ok());
    let Some(error) = parsed.as_ref().and_then(|value| value.get("error")) else {
        return DispatchOutcome::Success;
    };
    DispatchOutcome::Failure {
        kind: error
            .get("data")
            .and_then(|data| data.get("kind"))
            .and_then(Value::as_str)
            .map(str::to_owned),
    }
}

/// Handle a frame on a dispatch thread with a panic backstop. `tools_call`
/// already contains handler panics; this outer layer guards everything else on
/// the request path, because a panic that escaped a dispatch thread would drop
/// the request without a response (the client hangs) and leak the in-flight
/// accounting — and on the mutation worker it would kill the FIFO loop, so
/// every later mutation would be silently swallowed.
fn handle_line_contained(
    server: &McpServer,
    line: &str,
    owner: Option<&OwnerEndpoint>,
) -> Option<String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        server.handle_line_maybe_remote(line, owner)
    }))
    .unwrap_or_else(|payload| {
        Some(error_frame_kinded(
            request_id(line),
            INTERNAL_ERROR,
            &format!(
                "Internal error: request handling panicked: {}",
                crate::types::panic_message(payload.as_ref())
            ),
            Some(kinds::INTERNAL),
            None,
        ))
    })
}

fn spawn_stdin_reader(tx: mpsc::Sender<ServerEvent>) {
    thread::spawn(move || {
        let stdin = io::stdin();
        for line in stdin.lock().lines() {
            match line {
                Ok(line) => {
                    if tx.send(ServerEvent::Line(line)).is_err() {
                        return;
                    }
                }
                Err(_) => break,
            }
        }
        let _ = tx.send(ServerEvent::InputClosed);
    });
}

#[doc(hidden)]
pub fn shutdown_drain(env_prefix: &str) -> Duration {
    std::env::var(format!("{env_prefix}_MCP_SHUTDOWN_DRAIN_MS"))
        .ok()
        .and_then(|raw| raw.parse::<u64>().ok())
        .filter(|millis| *millis > 0)
        .map(Duration::from_millis)
        .unwrap_or(DEFAULT_SHUTDOWN_DRAIN)
}

#[cfg(unix)]
fn parent_watchdog_interval(env_prefix: &str) -> Duration {
    std::env::var(format!("{env_prefix}_MCP_PARENT_WATCHDOG_MS"))
        .ok()
        .and_then(|raw| raw.parse::<u64>().ok())
        .filter(|millis| *millis > 0)
        .map(Duration::from_millis)
        .unwrap_or(DEFAULT_PARENT_WATCHDOG_INTERVAL)
}

#[cfg(unix)]
fn current_parent_pid() -> libc::pid_t {
    unsafe { libc::getppid() }
}

#[cfg(target_os = "linux")]
fn arm_parent_death_signal() {
    unsafe {
        libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM, 0, 0, 0);
    }
}

#[cfg(all(unix, not(target_os = "linux")))]
fn arm_parent_death_signal() {}

#[cfg(unix)]
#[doc(hidden)]
pub fn parent_disappeared(original_parent: libc::pid_t, current_parent: libc::pid_t) -> bool {
    current_parent <= 1 || current_parent != original_parent
}

#[cfg(unix)]
fn spawn_parent_watchdog(env_prefix: &str, tx: mpsc::Sender<ServerEvent>) {
    let original_parent = current_parent_pid();
    arm_parent_death_signal();
    spawn_parent_watchdog_with(
        tx,
        parent_watchdog_interval(env_prefix),
        original_parent,
        current_parent_pid,
    );
}

#[cfg(unix)]
#[doc(hidden)]
pub fn spawn_parent_watchdog_with(
    tx: mpsc::Sender<ServerEvent>,
    interval: Duration,
    original_parent: libc::pid_t,
    current_parent: impl Fn() -> libc::pid_t + Send + 'static,
) {
    thread::spawn(move || loop {
        if parent_disappeared(original_parent, current_parent()) {
            let _ = tx.send(ServerEvent::ParentGone);
            break;
        }
        thread::sleep(interval);
    });
}

#[cfg(windows)]
fn spawn_parent_watchdog(_env_prefix: &str, tx: mpsc::Sender<ServerEvent>) {
    let Some(parent_pid) = windows_parent_pid() else {
        return;
    };
    thread::spawn(move || {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{OpenProcess, WaitForSingleObject};
        const SYNCHRONIZE: u32 = 0x0010_0000;
        const INFINITE: u32 = u32::MAX;
        unsafe {
            let handle = OpenProcess(SYNCHRONIZE, 0, parent_pid);
            if handle.is_null() {
                return;
            }
            WaitForSingleObject(handle, INFINITE);
            CloseHandle(handle);
        }
        let _ = tx.send(ServerEvent::ParentGone);
    });
}

#[cfg(windows)]
fn windows_parent_pid() -> Option<u32> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    let me = std::process::id();
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return None;
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut parent = None;
        if Process32FirstW(snapshot, &mut entry) != 0 {
            loop {
                if entry.th32ProcessID == me {
                    parent = Some(entry.th32ParentProcessID);
                    break;
                }
                if Process32NextW(snapshot, &mut entry) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snapshot);
        parent
    }
}

#[cfg(not(any(unix, windows)))]
fn spawn_parent_watchdog(_env_prefix: &str, _tx: mpsc::Sender<ServerEvent>) {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{ExecutionPolicy, ToolSpec, INTERNAL_ERROR};
    use serde_json::json;

    /// Run `f` with the default panic hook silenced, so tests that provoke an
    /// intentional handler panic keep the output clean.
    fn with_quiet_panics<T>(f: impl FnOnce() -> T) -> T {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let value = f();
        std::panic::set_hook(previous);
        value
    }

    fn panicking_server(mutating: bool) -> McpServer {
        let boom = |_ctx: &ToolContext, _args: &Value| -> crate::types::ToolResult {
            panic!("boom in handler")
        };
        let schema = json!({ "type": "object", "properties": {} });
        let tool = if mutating {
            ToolSpec::write("todo_boom", "Panic", schema, boom)
        } else {
            ToolSpec::read("todo_boom", "Panic", schema, boom)
        };
        McpServer::new(
            ServerConfig::new("todo", "0.1.0", ".")
                .tool(tool)
                .tool(ToolSpec::write(
                    "todo_create",
                    "Create",
                    json!({ "type": "object", "properties": {} }),
                    |_ctx, _args| Ok(json!({ "created": true })),
                )),
        )
    }

    fn call_frame(id: u32, tool: &str) -> String {
        json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": { "name": tool, "arguments": {} }
        })
        .to_string()
    }

    #[test]
    fn panicking_tool_returns_internal_error_frame() {
        let raw = with_quiet_panics(|| {
            panicking_server(false)
                .handle_line(&call_frame(7, "todo_boom"))
                .unwrap()
        });
        let response: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(response["id"], 7);
        assert_eq!(response["error"]["code"], INTERNAL_ERROR);
        let message = response["error"]["message"].as_str().unwrap();
        assert!(message.contains("todo_boom"), "names the tool: {message}");
        assert!(
            message.contains("boom in handler"),
            "carries the panic message: {message}"
        );
    }

    #[test]
    fn panicking_read_still_completes_with_an_error_response() {
        with_quiet_panics(|| {
            let (tx, rx) = mpsc::channel();
            let dispatch = Dispatch::new(panicking_server(false), tx, None);
            dispatch.dispatch(call_frame(8, "todo_boom"));
            let event = rx
                .recv_timeout(Duration::from_secs(5))
                .expect("a panicking read must still complete (else the request hangs forever)");
            let ServerEvent::Completed(Some(raw)) = event else {
                panic!("expected a completed response, got {event:?}");
            };
            let response: Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(response["id"], 8);
            assert_eq!(response["error"]["code"], INTERNAL_ERROR);
        });
    }

    #[test]
    fn panicking_mutation_does_not_kill_the_worker() {
        with_quiet_panics(|| {
            let (tx, rx) = mpsc::channel();
            let dispatch = Dispatch::new(panicking_server(true), tx, None);
            dispatch.dispatch(call_frame(9, "todo_boom"));
            dispatch.dispatch(call_frame(10, "todo_create"));

            let mut by_id = std::collections::BTreeMap::new();
            for _ in 0..2 {
                let event = rx
                    .recv_timeout(Duration::from_secs(5))
                    .expect("both mutations must complete; a panic must not kill the FIFO worker");
                let ServerEvent::Completed(Some(raw)) = event else {
                    panic!("expected a completed response, got {event:?}");
                };
                let response: Value = serde_json::from_str(&raw).unwrap();
                by_id.insert(response["id"].as_u64().unwrap(), response);
            }
            assert_eq!(by_id[&9]["error"]["code"], INTERNAL_ERROR);
            assert_eq!(by_id[&10]["result"]["structuredContent"]["created"], true);
        });
    }

    #[test]
    fn dispatch_hook_attributes_queue_handler_and_total_time() {
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let records = Arc::new(Mutex::new(Vec::<DispatchRecord>::new()));
        let captured = Arc::clone(&records);
        let blocker_rx = Arc::clone(&release_rx);
        let server = McpServer::new(
            ServerConfig::new("todo", "0.1.0", ".")
                .on_dispatch(move |record| captured.lock().unwrap().push(record.clone()))
                .tool(ToolSpec::write(
                    "blocker",
                    "Hold the serialized worker",
                    json!({ "type": "object" }),
                    move |_ctx, _args| {
                        entered_tx.send(()).unwrap();
                        blocker_rx.lock().unwrap().recv().unwrap();
                        Ok(json!({ "done": true }))
                    },
                ))
                .tool(ToolSpec::write(
                    "slow_write",
                    "Do measurable work",
                    json!({ "type": "object" }),
                    |_ctx, _args| {
                        thread::sleep(Duration::from_millis(40));
                        Ok(json!({ "done": true }))
                    },
                )),
        );
        let (events_tx, events_rx) = mpsc::channel();
        let dispatch = Dispatch::new(server, events_tx, None);
        dispatch.dispatch(call_frame(20, "blocker"));
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        dispatch.dispatch(call_frame(21, "slow_write"));
        thread::sleep(Duration::from_millis(60));
        release_tx.send(()).unwrap();
        for _ in 0..2 {
            assert!(matches!(
                events_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
                ServerEvent::Completed(Some(_))
            ));
        }

        let records = records.lock().unwrap();
        let slow = records
            .iter()
            .find(|record| record.tool_name == "slow_write")
            .unwrap();
        assert!(slow.mutating);
        assert_eq!(slow.execution, ExecutionPolicy::Serialized);
        assert_eq!(slow.location, DispatchLocation::Local);
        assert_eq!(slow.owner_generation, None);
        assert!(slow.queue_wait >= Duration::from_millis(50));
        assert!(slow.handler_duration.unwrap() >= Duration::from_millis(35));
        assert_eq!(slow.owner_round_trip, None);
        assert!(slow.total >= slow.queue_wait + slow.handler_duration.unwrap());
        assert_eq!(slow.outcome, DispatchOutcome::Success);
    }

    #[test]
    fn dispatch_hook_carries_failure_kind() {
        let records = Arc::new(Mutex::new(Vec::<DispatchRecord>::new()));
        let captured = Arc::clone(&records);
        let server = McpServer::new(
            ServerConfig::new("todo", "0.1.0", ".")
                .on_dispatch(move |record| captured.lock().unwrap().push(record.clone()))
                .tool(ToolSpec::read(
                    "fails",
                    "Fail predictably",
                    json!({ "type": "object" }),
                    |_ctx, _args| {
                        Err(crate::types::ToolError::invalid_params("bad input")
                            .with_kind(kinds::INVALID_INPUT))
                    },
                )),
        );
        let (events_tx, events_rx) = mpsc::channel();
        Dispatch::new(server, events_tx, None).dispatch(call_frame(22, "fails"));
        assert!(matches!(
            events_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            ServerEvent::Completed(Some(_))
        ));
        let records = records.lock().unwrap();
        assert_eq!(
            records[0].outcome,
            DispatchOutcome::Failure {
                kind: Some(kinds::INVALID_INPUT.to_string())
            }
        );
    }

    #[test]
    fn absent_dispatch_hook_preserves_response() {
        let server = panicking_server(false);
        let expected = server.handle_line(&call_frame(23, "todo_create"));
        let (events_tx, events_rx) = mpsc::channel();
        Dispatch::new(server, events_tx, None).dispatch(call_frame(23, "todo_create"));
        let ServerEvent::Completed(actual) =
            events_rx.recv_timeout(Duration::from_secs(2)).unwrap()
        else {
            panic!("expected completed response")
        };
        assert_eq!(actual, expected);
    }

    #[test]
    fn serial_mode_answers_in_submission_order_and_exits_on_input_close() {
        let server = McpServer::new(
            ServerConfig::new("todo", "0.1.0", ".")
                .serial()
                .tool(ToolSpec::read(
                    "todo_status",
                    "Return status",
                    json!({ "type": "object", "properties": {} }),
                    |_ctx, _args| Ok(json!({ "ok": true })),
                ))
                .tool(ToolSpec::write(
                    "todo_create",
                    "Create",
                    json!({ "type": "object", "properties": {} }),
                    |_ctx, _args| Ok(json!({ "created": true })),
                )),
        );

        let (events_tx, events_rx) = mpsc::channel();
        let feeder = events_tx.clone();
        feeder
            .send(ServerEvent::Line(call_frame(1, "todo_status")))
            .unwrap();
        feeder
            .send(ServerEvent::Line(call_frame(2, "todo_create")))
            .unwrap();
        feeder
            .send(ServerEvent::Line(call_frame(3, "todo_status")))
            .unwrap();
        feeder.send(ServerEvent::InputClosed).unwrap();
        drop(feeder);

        let mut out = Vec::new();
        let code = server.run_event_loop(events_tx, events_rx, None, None, &mut out);
        assert_eq!(code, 0, "loop exits cleanly on input close");

        let ids: Vec<i64> = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|line| {
                serde_json::from_str::<Value>(line).unwrap()["id"]
                    .as_i64()
                    .unwrap()
            })
            .collect();
        assert_eq!(
            ids,
            vec![1, 2, 3],
            "serial mode answers reads and mutations strictly in submission order"
        );
    }

    fn cancellation_test_server(
        started: mpsc::Sender<()>,
        release: mpsc::Receiver<()>,
        committed: Arc<std::sync::atomic::AtomicBool>,
    ) -> McpServer {
        let release = Arc::new(Mutex::new(release));
        McpServer::new(
            ServerConfig::new("todo", "0.1.0", ".").tool(ToolSpec::write(
                "todo_commit",
                "Commit after the test releases the handler",
                json!({ "type": "object", "properties": {} }),
                move |_ctx, _args| {
                    started.send(()).unwrap();
                    release.lock().unwrap().recv().unwrap();
                    committed.store(true, std::sync::atomic::Ordering::SeqCst);
                    Ok(json!({ "committed": true }))
                },
            )),
        )
    }

    #[test]
    fn cancelled_notification_does_not_abort_a_running_mutation_or_poison_connection() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let committed = Arc::new(AtomicBool::new(false));
        let server = cancellation_test_server(started_tx, release_rx, committed.clone());
        let (events_tx, events_rx) = mpsc::channel();
        let feeder = events_tx.clone();
        let feed = thread::spawn(move || {
            feeder
                .send(ServerEvent::Line(call_frame(41, "todo_commit")))
                .unwrap();
            started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            feeder
                .send(ServerEvent::Line(
                    r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":41,"reason":"client timeout"}}"#.to_string(),
                ))
                .unwrap();
            release_tx.send(()).unwrap();
            feeder
                .send(ServerEvent::Line(
                    r#"{"jsonrpc":"2.0","id":42,"method":"ping"}"#.to_string(),
                ))
                .unwrap();
            feeder.send(ServerEvent::InputClosed).unwrap();
        });

        let mut out = Vec::new();
        assert_eq!(
            server.run_event_loop(events_tx, events_rx, None, None, &mut out),
            0
        );
        feed.join().unwrap();
        assert!(committed.load(Ordering::SeqCst));
        let mut ids: Vec<i64> = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|line| {
                serde_json::from_str::<Value>(line).unwrap()["id"]
                    .as_i64()
                    .unwrap()
            })
            .collect();
        ids.sort_unstable();
        assert_eq!(
            ids,
            vec![41, 42],
            "cancel emits no frame; ping still answers"
        );
    }

    #[test]
    fn input_close_drains_a_running_mutation_to_commit() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let committed = Arc::new(AtomicBool::new(false));
        let server = cancellation_test_server(started_tx, release_rx, committed.clone());
        let (events_tx, events_rx) = mpsc::channel();
        let feeder = events_tx.clone();
        let feed = thread::spawn(move || {
            feeder
                .send(ServerEvent::Line(call_frame(43, "todo_commit")))
                .unwrap();
            started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            feeder.send(ServerEvent::InputClosed).unwrap();
            release_tx.send(()).unwrap();
        });

        let mut out = Vec::new();
        assert_eq!(
            server.run_event_loop(events_tx, events_rx, None, None, &mut out),
            0
        );
        feed.join().unwrap();
        assert!(committed.load(Ordering::SeqCst));
        let response: Value =
            serde_json::from_str(String::from_utf8(out).unwrap().lines().next().unwrap()).unwrap();
        assert_eq!(response["id"], 43);
        assert_eq!(response["result"]["structuredContent"]["committed"], true);
    }

    #[test]
    fn before_tool_hook_short_circuits_with_its_error() {
        let server = McpServer::new(
            ServerConfig::new("todo", "0.1.0", ".")
                .tool(ToolSpec::read(
                    "todo_status",
                    "Return status",
                    json!({ "type": "object", "properties": {} }),
                    |_ctx, _args| Ok(json!({ "ok": true })),
                ))
                .before_tool(|_ctx, name, _args| {
                    if name == "todo_status" {
                        Err(crate::types::ToolError::new(-32050, "index is stale"))
                    } else {
                        Ok(())
                    }
                }),
        );
        let raw = server.handle_line(&call_frame(11, "todo_status")).unwrap();
        let response: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(response["error"]["code"], -32050);
        assert_eq!(response["error"]["message"], "index is stale");
    }

    #[test]
    fn before_tool_hook_passes_through_on_ok() {
        let server = McpServer::new(
            ServerConfig::new("todo", "0.1.0", ".")
                .tool(ToolSpec::read(
                    "todo_status",
                    "Return status",
                    json!({ "type": "object", "properties": {} }),
                    |_ctx, _args| Ok(json!({ "ok": true })),
                ))
                .before_tool(|_ctx, _name, _args| Ok(())),
        );
        let raw = server.handle_line(&call_frame(12, "todo_status")).unwrap();
        let response: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(response["result"]["structuredContent"]["ok"], true);
    }

    #[test]
    fn tools_list_annotations_derive_read_only_and_merge_overrides() {
        let server = McpServer::new(
            ServerConfig::new("todo", "0.1.0", ".")
                .tool(ToolSpec::read(
                    "todo_status",
                    "Return status",
                    json!({ "type": "object", "properties": {} }),
                    |_ctx, _args| Ok(json!({ "ok": true })),
                ))
                .tool(
                    ToolSpec::write(
                        "todo_regen",
                        "Regenerate",
                        json!({ "type": "object", "properties": {} }),
                        |_ctx, _args| Ok(json!({ "ok": true })),
                    )
                    .with_annotations(json!({ "destructiveHint": true })),
                ),
        );
        let raw = server
            .handle_line(r#"{"jsonrpc":"2.0","id":13,"method":"tools/list"}"#)
            .unwrap();
        let response: Value = serde_json::from_str(&raw).unwrap();
        let tools = response["result"]["tools"].as_array().unwrap();
        assert_eq!(tools[0]["annotations"]["readOnlyHint"], true);
        assert_eq!(tools[0]["annotations"].get("destructiveHint"), None);
        assert_eq!(tools[1]["annotations"]["readOnlyHint"], false);
        assert_eq!(tools[1]["annotations"]["destructiveHint"], true);
    }

    // FIX-02: known JSON-RPC methods must not reply to notification-shaped
    // frames (no `id` key), and a notification-shaped tools/call must not
    // execute; ordinary requests — including the unchanged `id: null` shape —
    // still respond.
    #[test]
    fn notification_shaped_known_methods_get_no_response_and_no_execution() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        let server = McpServer::new(
            ServerConfig::new("todo", "0.1.0", ".").tool(ToolSpec::write(
                "todo_create",
                "Create",
                json!({ "type": "object", "properties": {} }),
                move |_ctx, _args| {
                    seen.fetch_add(1, Ordering::SeqCst);
                    Ok(json!({ "ok": true }))
                },
            )),
        );
        for line in [
            r#"{"jsonrpc":"2.0","method":"ping"}"#,
            r#"{"jsonrpc":"2.0","method":"tools/list"}"#,
            r#"{"jsonrpc":"2.0","method":"initialize","params":{}}"#,
            r#"{"jsonrpc":"2.0","method":"resources/list"}"#,
            r#"{"jsonrpc":"2.0","method":"tools/call","params":{"name":"todo_create","arguments":{}}}"#,
            r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":99}}"#,
            r#"{"jsonrpc":"2.0","method":"notifications/vendor_unknown"}"#,
        ] {
            assert_eq!(
                server.handle_line(line),
                None,
                "notification-shaped frame must get no response: {line}"
            );
        }
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "a notification-shaped tools/call must not execute the tool"
        );
        // Ordinary requests still respond.
        let raw = server
            .handle_line(r#"{"jsonrpc":"2.0","id":21,"method":"ping"}"#)
            .unwrap();
        let response: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(response["id"], 21);
        let raw = server
            .handle_line(
                r#"{"jsonrpc":"2.0","id":22,"method":"tools/call","params":{"name":"todo_create","arguments":{}}}"#,
            )
            .unwrap();
        let response: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(response["result"]["structuredContent"]["ok"], true);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        // `id: null` handling is unchanged: request-shaped, still answered.
        let raw = server
            .handle_line(r#"{"jsonrpc":"2.0","id":null,"method":"ping"}"#)
            .unwrap();
        let response: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(response["id"], Value::Null);
    }

    // FIX-02: the owner-forwarding fence — a frame with no `id` key is never
    // forwarded to the resident owner (whose reply the transport would wait
    // on); it is handled locally, where dispatch drops it.
    #[test]
    fn notification_shaped_tools_call_is_never_forwarded_to_an_owner() {
        assert!(!line_is_request(
            r#"{"jsonrpc":"2.0","method":"tools/call","params":{"name":"t","arguments":{}}}"#
        ));
        assert!(line_is_request(
            r#"{"jsonrpc":"2.0","id":null,"method":"tools/call"}"#
        ));
        assert!(line_is_request(
            r#"{"jsonrpc":"2.0","id":7,"method":"tools/call"}"#
        ));
        assert!(!line_is_request("not json"));
    }

    #[test]
    fn resources_absent_stays_method_not_found_and_unadvertised() {
        let server = McpServer::new(ServerConfig::new("todo", "0.1.0", "."));
        let raw = server
            .handle_line(r#"{"jsonrpc":"2.0","id":14,"method":"resources/list"}"#)
            .unwrap();
        let response: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(response["error"]["code"], METHOD_NOT_FOUND);

        let raw = server
            .handle_line(r#"{"jsonrpc":"2.0","id":15,"method":"initialize","params":{}}"#)
            .unwrap();
        let init: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(init["result"]["capabilities"].get("resources"), None);
    }

    #[test]
    fn resources_provider_serves_list_and_closed_set_read() {
        let server = McpServer::new(ServerConfig::new("todo", "0.1.0", ".").resources(|_ctx| {
            vec![crate::resources::ResourceEntry {
                uri: "app://brief".to_string(),
                name: "brief".to_string(),
                description: "The protocol.".to_string(),
                mime_type: "text/plain".to_string(),
                content: crate::resources::ResourceContent::Inline("be excellent".to_string()),
            }]
        }));

        let raw = server
            .handle_line(r#"{"jsonrpc":"2.0","id":16,"method":"initialize","params":{}}"#)
            .unwrap();
        let init: Value = serde_json::from_str(&raw).unwrap();
        assert!(init["result"]["capabilities"]["resources"].is_object());

        let raw = server
            .handle_line(r#"{"jsonrpc":"2.0","id":17,"method":"resources/list"}"#)
            .unwrap();
        let listed: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(listed["result"]["resources"][0]["uri"], "app://brief");

        let raw = server
            .handle_line(r#"{"jsonrpc":"2.0","id":18,"method":"resources/read","params":{"uri":"app://brief"}}"#)
            .unwrap();
        let read: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(read["result"]["contents"][0]["text"], "be excellent");

        let raw = server
            .handle_line(r#"{"jsonrpc":"2.0","id":19,"method":"resources/read","params":{"uri":"file:///etc/passwd"}}"#)
            .unwrap();
        let rejected: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(rejected["error"]["code"], INVALID_PARAMS);
    }

    #[test]
    fn capture_recovers_from_a_panicking_command() {
        with_quiet_panics(|| {
            let panicked = crate::capture::capture_stdout(std::path::Path::new("."), || {
                panic!("boom in command")
            });
            let (_text, result) = panicked.expect("capture machinery survives a panic");
            let message = result.expect_err("panic surfaces as a command error");
            assert!(message.contains("panicked"), "{message}");

            // A subsequent capture still works — stdout was restored, the fd not
            // leaked to the dead pipe.
            let (_text2, result2) =
                crate::capture::capture_stdout(std::path::Path::new("."), || Ok(()))
                    .expect("second capture works");
            assert!(result2.is_ok(), "capture works after a prior panic");
        });
    }

    #[test]
    fn initialize_echoes_protocol_and_lists_tools() {
        let server = McpServer::new(
            ServerConfig::new("todo", "0.1.0", ".")
                .instructions("Use todo_* tools.")
                .tool(ToolSpec::read(
                    "todo_status",
                    "Return status",
                    json!({ "type": "object", "properties": {} }),
                    |_ctx, _args| Ok(json!({ "ok": true })),
                )),
        );
        let init = server.handle_line(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05"}}"#,
        ).unwrap();
        let init: Value = serde_json::from_str(&init).unwrap();
        assert_eq!(init["result"]["protocolVersion"], "2024-11-05");
        assert_eq!(init["result"]["serverInfo"]["name"], "todo");
        assert!(init["result"]["instructions"]
            .as_str()
            .unwrap()
            .contains("todo_"));

        let tools = server
            .handle_line(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#)
            .unwrap();
        let tools: Value = serde_json::from_str(&tools).unwrap();
        assert_eq!(tools["result"]["tools"][0]["name"], "todo_status");
        assert_eq!(tools["result"].get("resultType"), None);
        assert_eq!(tools["result"].get("_meta"), None);
    }

    fn stateless_metadata(version: &str) -> Value {
        json!({
            "io.modelcontextprotocol/protocolVersion": version,
            "io.modelcontextprotocol/clientInfo": {
                "name": "frame-test",
                "version": "1.0.0",
            },
            "io.modelcontextprotocol/clientCapabilities": {},
        })
    }

    fn stateless_test_server() -> McpServer {
        McpServer::new(
            ServerConfig::new("todo", "0.1.0", ".")
                .instructions("Use todo_* tools.")
                .tool(ToolSpec::read(
                    "todo_status",
                    "Return status",
                    json!({ "type": "object", "properties": {} }),
                    |_ctx, _args| Ok(json!({ "ok": true })),
                )),
        )
    }

    #[test]
    fn stateless_discovery_reports_versions_capabilities_and_identity() {
        let server = stateless_test_server();
        let response = server
            .handle_line(
                &json!({
                    "jsonrpc": "2.0",
                    "id": "discover-1",
                    "method": "server/discover",
                    "params": { "_meta": stateless_metadata(STATELESS_PROTOCOL_VERSION) },
                })
                .to_string(),
            )
            .unwrap();
        let response: Value = serde_json::from_str(&response).unwrap();
        assert_eq!(response["result"]["resultType"], "complete");
        assert_eq!(response["result"]["supportedVersions"][0], "2026-07-28");
        assert!(response["result"]["capabilities"]["tools"].is_object());
        assert_eq!(response["result"]["ttlMs"], 0);
        assert_eq!(response["result"]["cacheScope"], "private");
        assert_eq!(
            response["result"]["_meta"]["io.modelcontextprotocol/serverInfo"],
            json!({ "name": "todo", "version": "0.1.0" })
        );
        assert_eq!(response["result"]["instructions"], "Use todo_* tools.");
    }

    #[test]
    fn stateless_list_and_call_need_no_initialize_and_carry_modern_results() {
        let server = stateless_test_server();
        let list = server
            .handle_line(
                &json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "tools/list",
                    "params": { "_meta": stateless_metadata(STATELESS_PROTOCOL_VERSION) },
                })
                .to_string(),
            )
            .unwrap();
        let list: Value = serde_json::from_str(&list).unwrap();
        assert_eq!(list["result"]["resultType"], "complete");
        assert_eq!(list["result"]["tools"][0]["name"], "todo_status");
        assert_eq!(list["result"]["ttlMs"], 0);
        assert_eq!(list["result"]["cacheScope"], "private");
        assert_eq!(
            list["result"]["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
            "todo"
        );

        let call = server
            .handle_line(
                &json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "tools/call",
                    "params": {
                        "_meta": stateless_metadata(STATELESS_PROTOCOL_VERSION),
                        "name": "todo_status",
                        "arguments": {},
                    },
                })
                .to_string(),
            )
            .unwrap();
        let call: Value = serde_json::from_str(&call).unwrap();
        assert_eq!(call["result"]["resultType"], "complete");
        assert_eq!(call["result"]["structuredContent"]["ok"], true);
        assert_eq!(
            call["result"]["_meta"]["io.modelcontextprotocol/serverInfo"]["version"],
            "0.1.0"
        );
    }

    #[test]
    fn stateless_request_rejects_an_unsupported_version_with_choices() {
        let server = stateless_test_server();
        let response = server
            .handle_line(
                &json!({
                    "jsonrpc": "2.0",
                    "id": 3,
                    "method": "tools/list",
                    "params": { "_meta": stateless_metadata("1900-01-01") },
                })
                .to_string(),
            )
            .unwrap();
        let response: Value = serde_json::from_str(&response).unwrap();
        assert_eq!(response["error"]["code"], UNSUPPORTED_PROTOCOL_VERSION);
        assert_eq!(response["error"]["data"]["requested"], "1900-01-01");
        assert!(response["error"]["data"]["supported"]
            .as_array()
            .unwrap()
            .iter()
            .any(|version| version == STATELESS_PROTOCOL_VERSION));
    }

    #[test]
    fn tool_call_returns_structured_content() {
        let server = McpServer::new(ServerConfig::new("todo", "0.1.0", ".").tool(ToolSpec::read(
            "todo_status",
            "Return status",
            json!({ "type": "object", "properties": {} }),
            |_ctx, _args| Ok(json!({ "ok": true })),
        )));
        let raw = server
            .handle_line(r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"todo_status","arguments":{}}}"#)
            .unwrap();
        let response: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(response["result"]["isError"], false);
        assert_eq!(response["result"]["structuredContent"]["ok"], true);
    }

    #[test]
    fn read_reattaches_to_a_registered_replacement_owner() {
        let dir = tempfile::tempdir().unwrap();
        let sidecar =
            SidecarConfig::new("todo", dir.path(), dir.path().join("cache")).app_version("0.1.0");
        let replacement = crate::sidecar::test_support::start_owner_thread(
            sidecar.clone(),
            |_line| {
                Some(
                    r#"{"jsonrpc":"2.0","id":31,"result":{"structuredContent":{"owner":"replacement"}}}"#
                        .to_string(),
                )
            },
        )
        .expect("replacement owner starts");
        crate::sidecar::test_support::write_endpoint(&sidecar, &replacement);
        let stale = crate::sidecar::test_support::unreachable_endpoint(&sidecar);

        let server = McpServer::new(
            ServerConfig::new("todo", "0.1.0", dir.path())
                .sidecar(sidecar)
                .tool(ToolSpec::read(
                    "todo_status",
                    "Return status",
                    json!({ "type": "object", "properties": {} }),
                    |_ctx, _args| Ok(json!({ "owner": "in-process" })),
                )),
        );
        let request = call_frame(31, "todo_status");

        let raw = server
            .handle_line_with_owner(&request, Some(&stale))
            .expect("replacement owner answers the read");
        let response: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(
            response["result"]["structuredContent"]["owner"],
            "replacement"
        );
        assert!(
            response["result"]["structuredContent"]
                .get("mcp_owner")
                .is_none(),
            "a replacement owner must re-attach instead of degrading the read"
        );
    }

    #[test]
    fn mutating_tool_is_serialized_by_dispatch() {
        let server = McpServer::new(
            ServerConfig::new("todo", "0.1.0", ".").tool(ToolSpec::write(
                "todo_create",
                "Create",
                json!({ "type": "object", "properties": {} }),
                |_ctx, _args| Ok(json!({ "created": true })),
            )),
        );
        assert!(server.line_calls_mutating_tool(
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"todo_create","arguments":{}}}"#
        ));
    }

    #[test]
    fn default_execution_policy_preserves_dynamic_read_write_dispatch() {
        let server = McpServer::new(ServerConfig::new("todo", "0.1.0", ".").tool(
            ToolSpec::dynamic(
                "todo_upsert",
                "Read or write",
                json!({ "type": "object" }),
                |args| args.get("write").and_then(Value::as_bool).unwrap_or(false),
                |_ctx, _args| Ok(json!({ "ok": true })),
            ),
        ));
        let frame = |id, write| {
            json!({
                "jsonrpc": "2.0", "id": id, "method": "tools/call",
                "params": { "name": "todo_upsert", "arguments": { "write": write } }
            })
            .to_string()
        };
        assert_eq!(
            server.line_execution_policy(&frame(1, false)),
            ExecutionPolicy::Concurrent
        );
        assert_eq!(
            server.line_execution_policy(&frame(2, true)),
            ExecutionPolicy::Serialized
        );
    }

    #[test]
    fn read_only_tools_share_one_lane_without_blocking_another_lane() {
        use std::sync::mpsc;
        use std::sync::{Arc, Mutex};

        let (entered_tx, entered_rx) = mpsc::channel::<&'static str>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let a_entered = entered_tx.clone();
        let a_release = release_rx.clone();
        let b_entered = entered_tx.clone();
        let c_entered = entered_tx;
        let server = McpServer::new(
            ServerConfig::new("todo", "0.1.0", ".")
                .tool(
                    ToolSpec::read(
                        "lane_a",
                        "First bridge read",
                        json!({ "type": "object" }),
                        move |_ctx, _args| {
                            a_entered.send("a").unwrap();
                            a_release
                                .lock()
                                .unwrap()
                                .recv_timeout(Duration::from_secs(5))
                                .unwrap();
                            Ok(json!({ "tool": "a" }))
                        },
                    )
                    .with_execution_policy(ExecutionPolicy::Lane("bridge".into())),
                )
                .tool(
                    ToolSpec::read(
                        "lane_b",
                        "Second bridge read",
                        json!({ "type": "object" }),
                        move |_ctx, _args| {
                            b_entered.send("b").unwrap();
                            Ok(json!({ "tool": "b" }))
                        },
                    )
                    .with_execution_policy(ExecutionPolicy::Lane("bridge".into())),
                )
                .tool(
                    ToolSpec::read(
                        "lane_c",
                        "Independent read",
                        json!({ "type": "object" }),
                        move |_ctx, _args| {
                            c_entered.send("c").unwrap();
                            Ok(json!({ "tool": "c" }))
                        },
                    )
                    .with_execution_policy(ExecutionPolicy::Lane("other".into())),
                ),
        );

        let listed: Value = serde_json::from_str(
            &server
                .handle_line(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#)
                .unwrap(),
        )
        .unwrap();
        assert!(listed["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .all(|tool| tool["annotations"]["readOnlyHint"] == true));

        let (events_tx, events_rx) = mpsc::channel();
        let dispatch = Dispatch::new(server, events_tx, None);
        dispatch.dispatch(call_frame(2, "lane_a"));
        assert_eq!(
            entered_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            "a"
        );
        dispatch.dispatch(call_frame(3, "lane_b"));
        dispatch.dispatch(call_frame(4, "lane_c"));
        assert_eq!(
            entered_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            "c",
            "a different lane must run while the bridge lane is occupied"
        );
        assert!(
            entered_rx.try_recv().is_err(),
            "the second bridge call must not enter while the first holds its lane"
        );
        release_tx.send(()).unwrap();
        assert_eq!(
            entered_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            "b"
        );
        for _ in 0..3 {
            assert!(matches!(
                events_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
                ServerEvent::Completed(Some(_))
            ));
        }
    }

    #[cfg(unix)]
    #[test]
    fn parent_disappeared_when_ppid_changes_or_reparents_to_init() {
        assert!(!parent_disappeared(42, 42));
        assert!(parent_disappeared(42, 43));
        assert!(parent_disappeared(42, 1));
    }

    #[test]
    fn live_but_unreachable_owner_refuses_mutation_without_local_write() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let applied = Arc::new(AtomicUsize::new(0));
        let applied_h = applied.clone();
        let sidecar =
            SidecarConfig::new("todo", dir.path(), dir.path().join("cache")).app_version("0.1.0");
        let unreachable = crate::sidecar::test_support::unreachable_endpoint(&sidecar);

        let server = McpServer::new(
            ServerConfig::new("todo", "0.1.0", dir.path())
                .sidecar(sidecar)
                .tool(ToolSpec::write(
                    "todo_create",
                    "Create",
                    json!({ "type": "object", "properties": {} }),
                    move |_ctx, _args| {
                        applied_h.fetch_add(1, Ordering::SeqCst);
                        Ok(json!({ "created": true }))
                    },
                )),
        );
        let request = json!({
            "jsonrpc": "2.0",
            "id": 41,
            "method": "tools/call",
            "params": { "name": "todo_create", "arguments": {} }
        })
        .to_string();

        let raw = server
            .handle_line_with_owner(&request, Some(&unreachable))
            .expect("must produce a fail-closed response frame");
        let response: Value = serde_json::from_str(&raw).unwrap();

        assert_eq!(response["id"], 41);
        assert_eq!(response["error"]["code"], OWNER_SERVICE_UNAVAILABLE);
        let message = response["error"]["message"].as_str().unwrap_or_default();
        assert!(
            message.contains("mutation refused; no changes were made"),
            "must be fail-closed: {message}"
        );
        assert_eq!(
            applied.load(Ordering::SeqCst),
            0,
            "the in-process mutating handler must not run while a live owner is unreachable"
        );
    }

    /// FIX-169: after the owner applies a mutation, a lost response must not be
    /// reported as "write refused" and must not re-send the mutation.
    #[test]
    fn mutation_response_lost_reports_verify_first_and_does_not_double_apply() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let applied = Arc::new(AtomicUsize::new(0));
        let applied_h = applied.clone();
        let sidecar =
            SidecarConfig::new("todo", dir.path(), dir.path().join("cache")).app_version("0.1.0");
        let owner = crate::sidecar::test_support::start_owner_thread_drop_response(
            sidecar.clone(),
            move |_line| {
                applied_h.fetch_add(1, Ordering::SeqCst);
                Some(
                    r#"{"jsonrpc":"2.0","id":42,"result":{"structuredContent":{"created":true}}}"#
                        .to_string(),
                )
            },
        )
        .expect("drop-response owner");
        crate::sidecar::test_support::write_endpoint(&sidecar, &owner);

        let server = McpServer::new(
            ServerConfig::new("todo", "0.1.0", dir.path())
                .sidecar(sidecar)
                .tool(ToolSpec::write(
                    "todo_create",
                    "Create",
                    json!({ "type": "object", "properties": {} }),
                    |_ctx, _args| Ok(json!({ "created": true })),
                )),
        );
        let request = json!({
            "jsonrpc": "2.0",
            "id": 42,
            "method": "tools/call",
            "params": { "name": "todo_create", "arguments": {} }
        })
        .to_string();

        let raw = server
            .handle_line_with_owner(&request, Some(&owner))
            .expect("must produce a response frame");
        let response: Value = serde_json::from_str(&raw).unwrap();

        assert_eq!(response["id"], 42);
        assert_eq!(response["error"]["code"], OWNER_SERVICE_UNAVAILABLE);
        let message = response["error"]["message"].as_str().unwrap_or_default();
        assert!(
            message.contains("write may have committed"),
            "must be verify-first, not write-refused: {message}"
        );
        assert!(
            !message.contains("write refused") && !message.contains("no changes were made"),
            "must not claim the write was refused: {message}"
        );
        assert_eq!(
            applied.load(Ordering::SeqCst),
            1,
            "owner must apply exactly once — no recover/re-send on ResponseLost"
        );
    }

    // ---- ERR-01 (DEC-04): structured failure kinds over the real stdio surface ----

    /// A handler's own refusal keeps its JSON-RPC code and gains a machine-readable
    /// kind, so a log or recovery routine can tell a refusal from a malfunction
    /// without parsing the sentence.
    #[test]
    fn a_handler_refusal_carries_its_kind_in_the_error_data() {
        let server = McpServer::new(ServerConfig::new("todo", "0.1.0", ".").tool(ToolSpec::read(
            "todo_show",
            "Show",
            json!({ "type": "object", "properties": {} }),
            |_ctx, _args| {
                Err(
                    crate::types::ToolError::invalid_params("id must be a string")
                        .with_kind(kinds::INVALID_INPUT)
                        .with_data(json!({ "field": "id" })),
                )
            },
        )));
        let raw = server
            .handle_line(
                &json!({
                    "jsonrpc": "2.0", "id": 7, "method": "tools/call",
                    "params": { "name": "todo_show", "arguments": {} }
                })
                .to_string(),
            )
            .expect("a request must produce a frame");
        let frame: Value = serde_json::from_str(&raw).unwrap();

        assert_eq!(frame["error"]["code"], crate::types::INVALID_PARAMS);
        assert_eq!(frame["error"]["data"]["kind"], kinds::INVALID_INPUT);
        assert_eq!(frame["error"]["data"]["field"], "id");
    }

    /// The addition is non-breaking: an untagged error serializes byte-identically
    /// to what it produced before kinds existed — no `data` member at all.
    #[test]
    fn an_untagged_error_serializes_exactly_as_before() {
        let server = McpServer::new(ServerConfig::new("todo", "0.1.0", ".").tool(ToolSpec::read(
            "todo_show",
            "Show",
            json!({ "type": "object", "properties": {} }),
            |_ctx, _args| Err(crate::types::ToolError::invalid_params("nope")),
        )));
        let raw = server
            .handle_line(
                &json!({
                    "jsonrpc": "2.0", "id": 8, "method": "tools/call",
                    "params": { "name": "todo_show", "arguments": {} }
                })
                .to_string(),
            )
            .unwrap();

        assert_eq!(
            raw,
            crate::response::error_frame(json!(8), crate::types::INVALID_PARAMS, "nope"),
            "an untagged error must be wire-identical to the pre-ERR-01 frame"
        );
        let frame: Value = serde_json::from_str(&raw).unwrap();
        assert!(frame["error"].get("data").is_none());
    }

    /// A live-but-unreachable owner is infrastructure, not a refusal: same code as
    /// today, now distinguishable from every ordinary rejection in the same log.
    #[test]
    fn an_unreachable_owner_is_classified_owner_unhealthy() {
        let dir = tempfile::tempdir().unwrap();
        let sidecar =
            SidecarConfig::new("todo", dir.path(), dir.path().join("cache")).app_version("0.1.0");
        let unreachable = crate::sidecar::test_support::unreachable_endpoint(&sidecar);
        let server = McpServer::new(
            ServerConfig::new("todo", "0.1.0", dir.path())
                .sidecar(sidecar)
                .tool(ToolSpec::write(
                    "todo_create",
                    "Create",
                    json!({ "type": "object", "properties": {} }),
                    |_ctx, _args| Ok(json!({ "created": true })),
                )),
        );
        let raw = server
            .handle_line_with_owner(
                &json!({
                    "jsonrpc": "2.0", "id": 9, "method": "tools/call",
                    "params": { "name": "todo_create", "arguments": {} }
                })
                .to_string(),
                Some(&unreachable),
            )
            .expect("must produce a fail-closed frame");
        let frame: Value = serde_json::from_str(&raw).unwrap();

        assert_eq!(frame["error"]["code"], OWNER_SERVICE_UNAVAILABLE);
        assert_eq!(frame["error"]["data"]["kind"], kinds::OWNER_UNHEALTHY);
        assert_eq!(frame["error"]["data"]["retry_safe"], true);
    }

    /// The dangerous case: the request was flushed and may already be committed.
    /// It must be classified outcome-unknown and explicitly NOT retry-safe, since
    /// a blind retry is the double-apply path (FIX-169).
    #[test]
    fn an_ambiguous_commit_is_classified_outcome_unknown_and_not_retry_safe() {
        let dir = tempfile::tempdir().unwrap();
        let sidecar =
            SidecarConfig::new("todo", dir.path(), dir.path().join("cache")).app_version("0.1.0");
        let owner = crate::sidecar::test_support::start_owner_thread_drop_response(
            sidecar.clone(),
            |_line| {
                Some(
                    r#"{"jsonrpc":"2.0","id":10,"result":{"structuredContent":{"created":true}}}"#
                        .to_string(),
                )
            },
        )
        .expect("drop-response owner");
        crate::sidecar::test_support::write_endpoint(&sidecar, &owner);

        let server = McpServer::new(
            ServerConfig::new("todo", "0.1.0", dir.path())
                .sidecar(sidecar)
                .tool(ToolSpec::write(
                    "todo_create",
                    "Create",
                    json!({ "type": "object", "properties": {} }),
                    |_ctx, _args| Ok(json!({ "created": true })),
                )),
        );
        let raw = server
            .handle_line_with_owner(
                &json!({
                    "jsonrpc": "2.0", "id": 10, "method": "tools/call",
                    "params": { "name": "todo_create", "arguments": {} }
                })
                .to_string(),
                Some(&owner),
            )
            .expect("must produce a frame");
        let frame: Value = serde_json::from_str(&raw).unwrap();

        assert_eq!(frame["error"]["code"], OWNER_SERVICE_UNAVAILABLE);
        assert_eq!(frame["error"]["data"]["kind"], kinds::OUTCOME_UNKNOWN);
        assert_eq!(frame["error"]["data"]["retry_safe"], false);
    }

    /// An unknown tool is caller error, and the frame names which tool — the kind
    /// makes it countable, the data makes it actionable.
    #[test]
    fn an_unknown_tool_is_classified_invalid_input() {
        let server = McpServer::new(ServerConfig::new("todo", "0.1.0", "."));
        let raw = server
            .handle_line(
                &json!({
                    "jsonrpc": "2.0", "id": 11, "method": "tools/call",
                    "params": { "name": "todo_nope", "arguments": {} }
                })
                .to_string(),
            )
            .unwrap();
        let frame: Value = serde_json::from_str(&raw).unwrap();

        assert_eq!(frame["error"]["data"]["kind"], kinds::INVALID_INPUT);
        assert_eq!(frame["error"]["data"]["tool"], "todo_nope");
    }

    // ---- BUSY-01: a working slow call is distinguishable from a hung one ----

    /// While a slow tool is still running, `activity/list` over the same frame
    /// surface names it with a growing elapsed time — the exact fact missing
    /// during the 226-second incident, where a healthy server hashing 5.1 GB
    /// looked identical to a wedge. Once the call returns, the lease is gone.
    #[test]
    fn a_running_tool_call_is_visible_in_activity_list_until_it_returns() {
        use std::sync::mpsc;
        use std::time::Duration;

        let (entered_tx, entered_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = std::sync::Mutex::new(release_rx);

        let server = std::sync::Arc::new(McpServer::new(
            ServerConfig::new("todo", "0.1.0", ".").tool(ToolSpec::read(
                "todo_slow",
                "Slow",
                json!({ "type": "object", "properties": {} }),
                move |_ctx, _args| {
                    entered_tx.send(()).unwrap();
                    let _ = release_rx
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(10));
                    Ok(json!({ "done": true }))
                },
            )),
        ));

        let worker = {
            let server = server.clone();
            std::thread::spawn(move || {
                server.handle_line(
                    &json!({
                        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                        "params": { "name": "todo_slow", "arguments": {} }
                    })
                    .to_string(),
                )
            })
        };

        entered_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the slow handler must start");

        let query = json!({ "jsonrpc": "2.0", "id": 2, "method": "activity/list" }).to_string();
        let first: Value = serde_json::from_str(&server.handle_line(&query).unwrap()).unwrap();
        let running = first["result"]["activities"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["label"] == "todo_slow (tools/call)")
            .cloned()
            .expect("the in-flight call must be listed");
        let first_elapsed = running["elapsed_ms"].as_u64().unwrap();

        std::thread::sleep(Duration::from_millis(30));
        let second: Value = serde_json::from_str(&server.handle_line(&query).unwrap()).unwrap();
        let later_elapsed = second["result"]["activities"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["label"] == "todo_slow (tools/call)")
            .and_then(|a| a["elapsed_ms"].as_u64())
            .expect("still running");
        assert!(
            later_elapsed > first_elapsed,
            "elapsed must grow while the call runs: {first_elapsed} -> {later_elapsed}"
        );

        release_tx.send(()).unwrap();
        worker.join().unwrap().expect("the slow call must answer");

        let after: Value = serde_json::from_str(&server.handle_line(&query).unwrap()).unwrap();
        assert!(
            !after["result"]["activities"]
                .as_array()
                .unwrap()
                .iter()
                .any(|a| a["label"] == "todo_slow (tools/call)"),
            "the lease must release when the call returns"
        );
    }

    /// A handler that panics still releases its lease — otherwise one bad tool
    /// would leave a phantom "running" entry forever.
    #[test]
    fn a_panicking_tool_call_leaves_no_activity_behind() {
        let server = panicking_server(false);
        let raw = with_quiet_panics(|| {
            server
                .handle_line(
                    &json!({
                        "jsonrpc": "2.0", "id": 3, "method": "tools/call",
                        "params": { "name": "todo_boom", "arguments": {} }
                    })
                    .to_string(),
                )
                .unwrap()
        });
        let frame: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(frame["error"]["code"], INTERNAL_ERROR);

        assert!(
            !crate::activity::snapshot()
                .iter()
                .any(|view| view.label.starts_with("todo_boom")),
            "a panicking handler must not leak its activity lease"
        );
    }
}

#[cfg(test)]
mod tool_response_hook_tests {
    use super::*;
    use crate::types::{ToolError, ToolSpec};
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn call(name: &str, args: Value) -> String {
        json!({"jsonrpc":"2.0", "id":17, "method":"tools/call", "params":{"name":name,"arguments":args}}).to_string()
    }

    fn config(root: &std::path::Path) -> ServerConfig {
        ServerConfig::new("example", "1", root)
            .tool(ToolSpec::read(
                "inspect",
                "Inspect",
                json!({"type":"object"}),
                |_, args| Ok(args.clone()),
            ))
            .tool(ToolSpec::read(
                "refuse",
                "Refuse",
                json!({"type":"object"}),
                |_, _| {
                    Err(ToolError::invalid_params("refused")
                        .with_kind(kinds::POLICY_REFUSAL)
                        .with_data(json!({"field":"id"})))
                },
            ))
    }

    fn annotated(config: ServerConfig, count: Arc<AtomicUsize>) -> McpServer {
        McpServer::new(config.tool_response_hook(move |ctx, name, args, frame| {
            assert_eq!(ctx.app_name, "example");
            frame["annotation"] = json!({"count":count.fetch_add(1, Ordering::SeqCst)+1,"name":name,"arguments":args});
        }))
    }

    fn frame(raw: Option<String>) -> Value {
        serde_json::from_str(&raw.unwrap()).unwrap()
    }

    #[test]
    fn local_success_and_typed_errors_are_annotated_once_with_original_arguments() {
        let count = Arc::new(AtomicUsize::new(0));
        let server = annotated(config(std::path::Path::new(".")), Arc::clone(&count));
        let args = json!({"id":"record", "labels":[]});
        let success = frame(server.handle_line(&call("inspect", args.clone())));
        assert_eq!(success["result"]["structuredContent"], args);
        assert_eq!(
            success["annotation"],
            json!({"count":1,"name":"inspect","arguments":args})
        );
        let error = frame(server.handle_line(&call("refuse", json!({"id":null}))));
        assert_eq!(error["annotation"]["count"], 2);
        assert_eq!(error["error"]["data"]["kind"], kinds::POLICY_REFUSAL);
        assert_eq!(error["error"]["data"]["field"], "id");
        let unknown = frame(server.handle_line(&call("unknown", json!("original-invalid-shape"))));
        assert_eq!(unknown["annotation"]["arguments"], "original-invalid-shape");
        assert_eq!(unknown["error"]["data"]["kind"], kinds::INVALID_INPUT);
        let omitted = frame(server.handle_line(
            r#"{"jsonrpc":"2.0","id":18,"method":"tools/call","params":{"name":"inspect"}}"#,
        ));
        assert_eq!(omitted["annotation"]["arguments"], Value::Null);
        assert_eq!(count.load(Ordering::SeqCst), 4);
    }

    #[test]
    fn ownerless_remote_boundary_does_not_double_annotate_local_fallback() {
        let count = Arc::new(AtomicUsize::new(0));
        let server = annotated(config(std::path::Path::new(".")), Arc::clone(&count));
        let result = frame(server.handle_line_maybe_remote(&call("inspect", json!({})), None));
        assert_eq!(result["annotation"]["count"], 1);
        let result = frame(server.handle_line_with_owner(&call("refuse", json!({})), None));
        assert_eq!(result["annotation"]["count"], 2);
        assert_eq!(count.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn shared_socket_owner_replies_get_independent_client_annotations_once() {
        let dir = tempfile::tempdir().unwrap();
        let sidecar =
            SidecarConfig::new("example", dir.path(), dir.path().join("cache")).app_version("1");
        let executed = Arc::new(AtomicUsize::new(0));
        let owner_count = Arc::clone(&executed);
        let owner_server = McpServer::new(config(dir.path()));
        let owner = sidecar::test_support::start_owner_thread(sidecar.clone(), move |line| {
            owner_count.fetch_add(1, Ordering::SeqCst);
            owner_server.handle_line(line)
        })
        .unwrap();
        let first_count = Arc::new(AtomicUsize::new(0));
        let second_count = Arc::new(AtomicUsize::new(0));
        let first = annotated(
            config(dir.path()).sidecar(sidecar.clone()),
            Arc::clone(&first_count),
        );
        let second = annotated(
            config(dir.path()).sidecar(sidecar),
            Arc::clone(&second_count),
        );
        for (client, name, expected) in [
            (&first, "inspect", 1),
            (&first, "refuse", 2),
            (&second, "inspect", 1),
            (&second, "refuse", 2),
        ] {
            let response = frame(
                client.handle_line_with_owner(&call(name, json!({"original":true})), Some(&owner)),
            );
            assert_eq!(response["annotation"]["count"], expected);
            assert_eq!(
                response["annotation"]["arguments"],
                json!({"original":true})
            );
            if name == "refuse" {
                assert_eq!(response["error"]["data"]["kind"], kinds::POLICY_REFUSAL);
            } else {
                assert_eq!(
                    response["result"]["structuredContent"],
                    json!({"original":true})
                );
            }
        }
        assert_eq!(first_count.load(Ordering::SeqCst), 2);
        assert_eq!(second_count.load(Ordering::SeqCst), 2);
        assert_eq!(executed.load(Ordering::SeqCst), 4);
    }

    #[test]
    fn degraded_read_annotations_are_added_before_one_client_hook() {
        let dir = tempfile::tempdir().unwrap();
        let sidecar =
            SidecarConfig::new("example", dir.path(), dir.path().join("cache")).app_version("1");
        let unreachable = sidecar::test_support::unreachable_endpoint(&sidecar);
        let count = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&count);
        let server = McpServer::new(config(dir.path()).sidecar(sidecar).tool_response_hook(
            move |_, _, _, frame| {
                assert_eq!(
                    frame["result"]["structuredContent"]["mcp_owner"]["state"],
                    "unreachable"
                );
                frame["annotation"] = json!(observed.fetch_add(1, Ordering::SeqCst) + 1);
            },
        ));
        let response =
            frame(server.handle_line_with_owner(&call("inspect", json!({})), Some(&unreachable)));
        assert_eq!(response["annotation"], 1);
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn non_tool_methods_and_notifications_never_invoke_the_hook() {
        let count = Arc::new(AtomicUsize::new(0));
        let server = annotated(config(std::path::Path::new(".")), Arc::clone(&count));
        for method in [
            "initialize",
            "tools/list",
            "ping",
            "activity/list",
            "unrecognized",
        ] {
            let request = json!({"jsonrpc":"2.0","id":1,"method":method}).to_string();
            assert!(server.handle_line_with_owner(&request, None).is_some());
        }
        assert!(server.handle_line("invalid JSON").is_some());
        assert!(server.handle_line(r#"{"jsonrpc":"2.0","method":"tools/call","params":{"name":"inspect","arguments":{}}}"#).is_none());
        assert!(server
            .handle_line(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
            .is_none());
        assert_eq!(count.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn panicking_hook_preserves_committed_local_reply_byte_for_byte() {
        let applied = Arc::new(AtomicUsize::new(0));
        let handler_applied = Arc::clone(&applied);
        let base = ServerConfig::new("example", "1", ".").tool(ToolSpec::write(
            "commit",
            "Commit",
            json!({"type":"object"}),
            move |_, _| {
                handler_applied.fetch_add(1, Ordering::SeqCst);
                Ok(json!({"committed":true}))
            },
        ));
        let plain = McpServer::new(base.clone());
        let hooked = McpServer::new(base.tool_response_hook(|_, _, _, frame| {
            *frame = json!({"error":"must not escape"});
            panic!("annotation failed after commit");
        }));
        let request = call("commit", json!({}));
        let original = plain.handle_line(&request).unwrap();
        assert_eq!(hooked.handle_line(&request).unwrap(), original);
        assert_eq!(
            applied.load(Ordering::SeqCst),
            2,
            "one application per submitted request"
        );
    }

    #[test]
    fn panicking_hook_preserves_forwarded_success_and_error_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let sidecar =
            SidecarConfig::new("example", dir.path(), dir.path().join("cache")).app_version("1");
        let successes = " {\"jsonrpc\":\"2.0\",\"id\":17,\"result\":{\"committed\":true}} ";
        let errors = " {\"jsonrpc\":\"2.0\",\"id\":17,\"error\":{\"code\":-32602,\"data\":{\"kind\":\"policy_refusal\"}}} ";
        let owner = sidecar::test_support::start_owner_thread(sidecar.clone(), move |line| {
            let message: Value = serde_json::from_str(line).unwrap();
            Some(
                if message["params"]["name"] == "inspect" {
                    successes
                } else {
                    errors
                }
                .to_string(),
            )
        })
        .unwrap();
        let client = McpServer::new(config(dir.path()).sidecar(sidecar).tool_response_hook(
            |_, _, _, frame| {
                *frame = Value::Null;
                panic!("cannot replace owner result");
            },
        ));
        for (name, original) in [("inspect", successes), ("refuse", errors)] {
            assert_eq!(
                client
                    .handle_line_with_owner(&call(name, json!({})), Some(&owner))
                    .unwrap(),
                original
            );
        }
    }

    #[test]
    fn absent_hook_preserves_local_and_forwarded_response_bytes() {
        let server = McpServer::new(config(std::path::Path::new(".")));
        for line in [
            call("inspect", json!({"value":1})),
            call("refuse", json!({})),
            "bad JSON".to_string(),
        ] {
            assert_eq!(
                server.handle_line(&line),
                server.handle_line_local_raw(&line)
            );
            assert_eq!(
                server.handle_line_with_owner(&line, None),
                server.handle_line_local_raw(&line)
            );
        }
        let dir = tempfile::tempdir().unwrap();
        let sidecar =
            SidecarConfig::new("example", dir.path(), dir.path().join("cache")).app_version("1");
        let original = " {\"jsonrpc\":\"2.0\",\"id\":17,\"result\":{\"value\":1}} ";
        let owner = sidecar::test_support::start_owner_thread(sidecar.clone(), move |_| {
            Some(original.to_string())
        })
        .unwrap();
        let client = McpServer::new(config(dir.path()).sidecar(sidecar));
        assert_eq!(
            client
                .handle_line_with_owner(&call("inspect", json!({})), Some(&owner))
                .unwrap(),
            original
        );
    }
}

//! Kiro over the Agent Client Protocol: `kiro-cli acp --agent-engine=v3`,
//! JSON-RPC 2.0 with one object per line on stdin/stdout, stderr kept in
//! a log file. One process per session, so a crash takes one attempt
//! with it and the cwd is the attempt's worktree. Verified against
//! kiro-cli 2.31.0 (KAS 0.66.34): `session/new` announces `configOptions`
//! with `model`, and the model changes with `session/set_config_option`.
//!
//! The same adapter runs Google's Antigravity CLI (`agy acp`,
//! `KiroAcp::antigravity()`) as plain ACP, with none of Kiro's
//! extensions: written from its documentation (agy 1.5), which names the
//! command and the protocol and nothing else, then checked against agy
//! 1.5.32: `session/new` announces `models.availableModels` and `modes`,
//! permission requests carry the call's `rawInput` and a string id.

use super::*;
use crate::domain::{HarnessId, HarnessKind, ModelOption, PermissionOption};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const ADAPTER_VERSION: &str = "kiro-acp-1";
const INIT_TIMEOUT: Duration = Duration::from_secs(45);
const SESSION_TIMEOUT: Duration = Duration::from_secs(90);
const CALL_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Engine {
    V2,
    V3,
    /// ACP as its specification has it, for an agent that is not Kiro.
    Standard,
}

pub struct KiroAcp {
    /// The harness this adapter answers for ("kiro", "antigravity").
    pub id: &'static str,
    /// Its command, as errors name it.
    pub program: &'static str,
    pub binary: PathBuf,
    pub engine: Engine,
    procs: Mutex<HashMap<String, Arc<Proc>>>,
}

/// One `kiro-cli acp` process and the bookkeeping its reader thread shares.
struct Proc {
    child: Mutex<Child>,
    pgid: i32,
    stdin: Mutex<ChildStdin>,
    native_session: Mutex<Option<String>>,
    inner: Arc<Mutex<Inner>>,
    log_path: PathBuf,
}

#[derive(Default)]
struct Inner {
    next_id: u64,
    waiting: HashMap<u64, Sender<Result<Value, Value>>>,
    /// Where `session/update` goes while a turn runs.
    turn: Option<Sender<HarnessEvent>>,
    /// Permission requests the agent is waiting on: our request id → JSON-RPC id.
    permissions: HashMap<String, Value>,
    tools: HashMap<String, (String, String)>,
    /// Each tool call's input (the command, the file and its text): Kiro's
    /// permission request names only the call, so this is its detail.
    inputs: HashMap<String, Value>,
    config_options: Value,
    models: Vec<ModelOption>,
    closed: bool,
}

impl KiroAcp {
    pub fn new() -> KiroAcp { KiroAcp { id: "kiro", program: "kiro-cli", binary: find_binary("KIRO_CLI_BIN", "kiro-cli"), engine: Engine::V3, procs: Mutex::new(HashMap::new()) } }

    /// Google's Antigravity CLI: `agy acp`.
    pub fn antigravity() -> KiroAcp { KiroAcp { id: "antigravity", program: "agy", binary: find_binary("AGY_BIN", "agy"), engine: Engine::Standard, procs: Mutex::new(HashMap::new()) } }

    fn proc_for(&self, session: &SessionRef) -> HarnessResult<Arc<Proc>> {
        self.procs.lock().unwrap().get(&session.id).cloned().ok_or_else(|| HarnessError::TransportLost("session has no process".into()))
    }

    fn spawn(&self, cwd: &PathBuf, log_name: &str, env: &[(String, String)]) -> HarnessResult<Arc<Proc>> {
        if !self.binary.exists() {
            return Err(HarnessError::RuntimeFailed(format!("{} not found at {}", self.program, self.binary.display())));
        }
        std::fs::create_dir_all(cwd).map_err(|e| HarnessError::RuntimeFailed(e.to_string()))?;
        let logs = crate::paths::home().join("logs");
        let _ = std::fs::create_dir_all(&logs);
        let log_path = logs.join(format!("{log_name}.stderr.log"));
        let stderr = std::fs::File::create(&log_path).map_err(|e| HarnessError::RuntimeFailed(e.to_string()))?;
        let mut cmd = Command::new(&self.binary);
        cmd.arg("acp");
        if self.engine == Engine::V3 { cmd.arg("--agent-engine=v3"); }
        cmd.envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
        cmd.current_dir(cwd).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::from(stderr));
        crate::platform::detach(&mut cmd);
        let mut child = cmd.spawn().map_err(|e| HarnessError::RuntimeFailed(format!("cannot start {} acp: {e}", self.program)))?;
        let pgid = child.id() as i32;
        let stdin = child.stdin.take().ok_or_else(|| HarnessError::RuntimeFailed("no stdin".into()))?;
        let stdout = child.stdout.take().ok_or_else(|| HarnessError::RuntimeFailed("no stdout".into()))?;
        let inner: Arc<Mutex<Inner>> = Arc::default();
        let reader_inner = inner.clone();
        let proc = Arc::new(Proc { child: Mutex::new(child), pgid, stdin: Mutex::new(stdin), native_session: Mutex::new(None), inner, log_path });
        let writer = proc.clone();
        std::thread::Builder::new()
            .name("kiro-acp-reader".into())
            .spawn(move || read_loop(stdout, reader_inner, writer))
            .map_err(|e| HarnessError::RuntimeFailed(e.to_string()))?;
        Ok(proc)
    }
}

impl Default for KiroAcp {
    fn default() -> Self { KiroAcp::new() }
}

/// Credits the v3 engine's sessions (`~/.kiro/sessions/<hash>/sess_*`, what
/// the guild runs over ACP) spent: each turn leaves a `usage_summary` in its
/// `messages.jsonl`. `workspace` keeps only the sessions that worked inside
/// that folder (an attempt's worktree); `month` ("2026-10", local time) only
/// the turns that ended in it. Returns the credits and the turns counted.
pub fn v3_credits(home: &Path, workspace: Option<&str>, month: Option<&str>) -> (f64, u32) {
    let mut total = (0.0, 0);
    let Ok(hashes) = std::fs::read_dir(home.join(".kiro").join("sessions")) else { return total };
    for session in hashes.flatten().filter_map(|h| std::fs::read_dir(h.path()).ok()).flat_map(|d| d.flatten()) {
        let dir = session.path();
        if !session.file_name().to_string_lossy().starts_with("sess_") { continue; }
        if let Some(folder) = workspace {
            let meta: Value = std::fs::read_to_string(dir.join("session.json")).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(Value::Null);
            let inside = meta.get("workspacePaths").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).any(|p| Path::new(p).starts_with(folder));
            if !inside { continue; }
        }
        for turn in kiro_turns(&dir.join("messages.jsonl"), month) {
            if month.is_some() && turn.month.as_deref() != month { continue; }
            total.0 += turn.used;
            total.1 += 1;
        }
    }
    total
}

/// One turn's spend, and the month it ended in (local time).
#[derive(Clone)]
struct KiroTurn {
    month: Option<String>,
    used: f64,
}

/// What was read of a session's `messages.jsonl`, up to byte `read`.
#[derive(Clone)]
struct KiroLog {
    modified: std::time::SystemTime,
    size: u64,
    read: u64,
    turns: Vec<KiroTurn>,
}

static KIRO_LOGS: Mutex<Option<HashMap<PathBuf, KiroLog>>> = Mutex::new(None);

/// The turns a `messages.jsonl` reports. These logs reach hundreds of MB and
/// the usage meter asks every 30 s, so they are read line by line, only when
/// they changed and only what was appended. A log last written before `month`
/// has no turn of it and is not opened.
fn kiro_turns(path: &Path, month: Option<&str>) -> Vec<KiroTurn> {
    let Ok(meta) = std::fs::metadata(path) else { return vec![] };
    let Ok(modified) = meta.modified() else { return vec![] };
    let written = chrono::DateTime::<chrono::Local>::from(modified).format("%Y-%m").to_string();
    if month.is_some_and(|m| written.as_str() < m) { return vec![]; }
    let known = KIRO_LOGS.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|logs| logs.get(path).cloned());
    let mut log = match known {
        Some(log) if log.modified == modified && log.size == meta.len() => return log.turns,
        // It grew: go on from where it was left. Otherwise it was rewritten.
        Some(log) if meta.len() > log.size => log,
        _ => KiroLog { modified, size: 0, read: 0, turns: vec![] },
    };
    if read_kiro_turns(path, &mut log).is_err() { return log.turns; }
    log.modified = modified;
    log.size = meta.len();
    let turns = log.turns.clone();
    KIRO_LOGS.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashMap::new).insert(path.to_path_buf(), log);
    turns
}

fn read_kiro_turns(path: &Path, log: &mut KiroLog) -> std::io::Result<()> {
    let mut file = std::fs::File::open(path)?;
    file.seek(SeekFrom::Start(log.read))?;
    let mut reader = BufReader::with_capacity(256 * 1024, file);
    let mut line = Vec::new();
    loop {
        line.clear();
        let n = reader.read_until(b'\n', &mut line)?;
        if n == 0 { return Ok(()); }
        let row = std::str::from_utf8(&line).ok().filter(|l| l.contains("\"usage_summary\"")).and_then(|l| serde_json::from_str::<Value>(l).ok());
        // A last line still being written is read again once it is whole.
        if row.is_none() && line.last() != Some(&b'\n') { return Ok(()); }
        log.read += n as u64;
        let Some(row) = row else { continue };
        let month = row.get("timestamp").and_then(Value::as_str).and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
            .map(|t| t.with_timezone(&chrono::Local).format("%Y-%m").to_string());
        let used = row.pointer("/payload/promptTurnSummaries").and_then(Value::as_array).into_iter().flatten()
            .filter_map(|s| s.get("usage").and_then(Value::as_f64)).sum();
        log.turns.push(KiroTurn { month, used });
    }
}

fn find_binary(variable: &str, name: &str) -> PathBuf {
    if let Ok(p) = std::env::var(variable) {
        if !p.is_empty() { return PathBuf::from(p); }
    }
    let home = dirs::home_dir().unwrap_or_default();
    for dir in [home.join(".local/bin"), PathBuf::from("/opt/homebrew/bin"), PathBuf::from("/usr/local/bin")] {
        if let Some(found) = crate::platform::in_dir(&dir, name) { return found; }
    }
    crate::platform::which(name).unwrap_or_else(|| PathBuf::from(name))
}

impl Proc {
    fn call(&self, method: &str, params: Value, timeout: Duration) -> HarnessResult<Value> {
        let (tx, rx) = channel();
        let id = {
            let mut inner = self.inner.lock().unwrap();
            if inner.closed { return Err(HarnessError::TransportLost("process ended".into())); }
            inner.next_id += 1;
            let id = inner.next_id;
            inner.waiting.insert(id, tx);
            id
        };
        self.write(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))?;
        match rx.recv_timeout(timeout) {
            Ok(Ok(result)) => Ok(result),
            Ok(Err(error)) => Err(classify(&error)),
            Err(_) => {
                self.inner.lock().unwrap().waiting.remove(&id);
                if self.inner.lock().unwrap().closed { Err(HarnessError::TransportLost("process ended".into())) } else { Err(HarnessError::Timeout) }
            }
        }
    }

    fn notify(&self, method: &str, params: Value) -> HarnessResult<()> {
        self.write(&json!({"jsonrpc": "2.0", "method": method, "params": params}))
    }

    fn write(&self, message: &Value) -> HarnessResult<()> {
        let mut line = message.to_string();
        line.push('\n');
        let mut stdin = self.stdin.lock().unwrap();
        stdin.write_all(line.as_bytes()).and_then(|_| stdin.flush()).map_err(|e| HarnessError::TransportLost(e.to_string()))
    }

    fn native(&self) -> HarnessResult<String> {
        self.native_session.lock().unwrap().clone().ok_or_else(|| HarnessError::RuntimeFailed("no native session".into()))
    }

    fn kill(&self) -> bool {
        crate::platform::terminate_tree(self.pgid, false);
        let mut child = self.child.lock().unwrap();
        for _ in 0..30 {
            if let Ok(Some(_)) = child.try_wait() { return true; }
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = child.kill();
        crate::platform::terminate_tree(self.pgid, true);
        matches!(child.try_wait(), Ok(Some(_)))
    }
}

fn classify(error: &Value) -> HarnessError {
    let message = error.get("message").and_then(Value::as_str).unwrap_or("").to_string();
    let lower = message.to_ascii_lowercase();
    if lower.contains("auth") || lower.contains("login") || lower.contains("credential") { HarnessError::AuthRequired(message) }
    else if lower.contains("rate") || lower.contains("throttl") || lower.contains("quota") { HarnessError::RateLimited { retry_after_seconds: None } }
    else if lower.contains("model") { HarnessError::ModelUnavailable(message) }
    else if lower.contains("method not found") { HarnessError::UnsupportedCapability("method") }
    else { HarnessError::RuntimeFailed(format!("{message} {}", error.get("data").map(|d| d.to_string()).unwrap_or_default()).trim().to_string()) }
}

/// Everything the process says: responses go to their caller, session
/// updates to the running turn, permission requests to the turn too (with
/// the JSON-RPC id kept so the answer can be written later), and any other
/// request from the agent is declined.
fn read_loop(stdout: std::process::ChildStdout, inner: Arc<Mutex<Inner>>, proc: Arc<Proc>) {
    for line in BufReader::new(stdout).lines() {
        let Ok(line) = line else { break };
        let Ok(msg) = serde_json::from_str::<Value>(&line) else { continue };
        let method = msg.get("method").and_then(Value::as_str).map(str::to_string);
        let id = msg.get("id").cloned();
        match (method, id) {
            (None, Some(id)) => {
                let Some(id) = id.as_u64() else { continue };
                let waiter = inner.lock().unwrap().waiting.remove(&id);
                if let Some(tx) = waiter {
                    let outcome = if let Some(err) = msg.get("error") { Err(err.clone()) } else { Ok(msg.get("result").cloned().unwrap_or(Value::Null)) };
                    let _ = tx.send(outcome);
                }
            }
            (Some(method), None) => handle_notification(&method, &msg, &inner),
            (Some(method), Some(id)) => handle_request(&method, id, &msg, &inner, &proc),
            (None, None) => {}
        }
    }
    let mut guard = inner.lock().unwrap();
    guard.closed = true;
    guard.waiting.clear();
    guard.turn = None;
}

fn handle_notification(method: &str, msg: &Value, inner: &Arc<Mutex<Inner>>) {
    let params = msg.get("params").cloned().unwrap_or(Value::Null);
    let mut guard = inner.lock().unwrap();
    let Some(turn) = guard.turn.clone() else { return };
    if method != "session/update" {
        let _ = turn.send(HarnessEvent::Raw(msg.clone()));
        return;
    }
    let update = params.get("update").cloned().unwrap_or(Value::Null);
    let kind = update.get("sessionUpdate").and_then(Value::as_str).unwrap_or("");
    let text = || update.get("content").and_then(|c| c.get("text")).and_then(Value::as_str).unwrap_or("").to_string();
    let event = match kind {
        "agent_message_chunk" => HarnessEvent::Text(text()),
        "agent_thought_chunk" => HarnessEvent::Thought(text()),
        "tool_call" | "tool_call_update" => {
            let id = update.get("toolCallId").and_then(Value::as_str).unwrap_or("").to_string();
            let known = guard.tools.get(&id).cloned();
            let title = update.get("title").and_then(Value::as_str).map(str::to_string).or(known.as_ref().map(|k| k.0.clone())).unwrap_or_default();
            let tool_kind = update.get("kind").and_then(Value::as_str).map(str::to_string).or(known.map(|k| k.1)).unwrap_or_else(|| "other".into());
            let status = update.get("status").and_then(Value::as_str).unwrap_or(if kind == "tool_call" { "pending" } else { "in_progress" }).to_string();
            guard.tools.insert(id.clone(), (title.clone(), tool_kind.clone()));
            if let Some(input) = update.get("rawInput").filter(|v| v.is_object()) { guard.inputs.insert(id.clone(), input.clone()); }
            let action = action_for_tool(&tool_kind, &title).to_string();
            let paths: Vec<String> = update.get("locations").and_then(Value::as_array).into_iter().flatten()
                .filter_map(|l| l.get("path").and_then(Value::as_str)).map(str::to_string).collect();
            HarnessEvent::Tool { id, title, kind: tool_kind, status, action, paths }
        }
        "plan" => HarnessEvent::Plan(update.get("entries").cloned().unwrap_or(Value::Null)),
        "config_option_update" | "current_mode_update" | "available_commands_update" => {
            if kind == "config_option_update" {
                if let Some(options) = update.get("configOptions") {
                    if let Some(model) = options.as_array().and_then(|a| a.iter().find(|o| o.get("id").and_then(Value::as_str) == Some("model"))) {
                        if let Some(current) = model.get("currentValue").and_then(Value::as_str) {
                            let _ = turn.send(HarnessEvent::ModelChanged { effective: current.into(), reason: "config_option_update".into() });
                        }
                    }
                }
            }
            HarnessEvent::Raw(msg.clone())
        }
        _ => HarnessEvent::Raw(msg.clone()),
    };
    let _ = turn.send(event);
}

/// What a permission is about: the input of the tool call it names (Kiro
/// sends that in the earlier `tool_call` update, not in the request).
fn permission_detail(tool: &Value, inputs: &HashMap<String, Value>) -> String {
    let id = tool.get("toolCallId").and_then(Value::as_str).unwrap_or("");
    tool.get("rawInput").filter(|v| v.is_object()).or_else(|| inputs.get(id)).map(|v| in_guild_words(v).to_string())
        .or_else(|| tool.get("content").map(|v| v.to_string())).unwrap_or_default()
}

/// A tool's input with the names the guild judges by: Antigravity calls
/// the command `CommandLine` and the file `Path`; the policy reads
/// `command` and `path`.
fn in_guild_words(input: &Value) -> Value {
    let mut out = input.clone();
    for (theirs, ours) in [("CommandLine", "command"), ("Path", "path")] {
        if let (Some(v), None) = (input.get(theirs).filter(|v| v.is_string()), input.get(ours)) { out[ours] = v.clone(); }
    }
    out
}

/// Antigravity titles a file tool with the file ("File calc.py"); the
/// guild knows file tools by what they do ("Edit File: calc.py").
fn permission_title(tool: &Value) -> String {
    let title = tool.get("title").and_then(Value::as_str).unwrap_or("Permission").to_string();
    let on_a_file = tool.pointer("/rawInput/Path").is_some_and(Value::is_string);
    match tool.get("kind").and_then(Value::as_str) {
        Some("edit") if on_a_file => format!("Edit File: {}", title.trim_start_matches("File ")),
        Some("read") if on_a_file => format!("Read File: {}", title.trim_start_matches("File ")),
        _ => title,
    }
}

fn handle_request(method: &str, id: Value, msg: &Value, inner: &Arc<Mutex<Inner>>, proc: &Arc<Proc>) {
    let params = msg.get("params").cloned().unwrap_or(Value::Null);
    if method == "session/request_permission" {
        let tool = params.get("toolCall").cloned().unwrap_or(Value::Null);
        let title = permission_title(&tool);
        let detail = permission_detail(&tool, &inner.lock().unwrap().inputs);
        let options: Vec<PermissionOption> = params
            .get("options")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .map(|o| PermissionOption {
                        id: o.get("optionId").and_then(Value::as_str).unwrap_or("").into(),
                        name: o.get("name").and_then(Value::as_str).unwrap_or("").into(),
                        kind: o.get("kind").and_then(Value::as_str).unwrap_or("").into(),
                    })
                    .collect()
            })
            .unwrap_or_default();
        // The id is a number from Kiro and a string from Antigravity.
        let request_id = format!("perm-{}", id.as_u64().map(|n| n.to_string()).or_else(|| id.as_str().map(str::to_string)).unwrap_or_else(|| id.to_string()));
        let mut guard = inner.lock().unwrap();
        guard.permissions.insert(request_id.clone(), id);
        if let Some(turn) = guard.turn.clone() {
            let _ = turn.send(HarnessEvent::PermissionRequested { request_id, title, detail, options });
        } else {
            // No turn to ask: decline rather than hang the agent.
            let jsonrpc_id = guard.permissions.remove(&request_id).unwrap();
            drop(guard);
            let _ = proc.write(&json!({"jsonrpc": "2.0", "id": jsonrpc_id, "result": {"outcome": {"outcome": "cancelled"}}}));
        }
        return;
    }
    // fs/*, terminal/* and extension requests: not offered in our client capabilities.
    let _ = proc.write(&json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": format!("{method} is not supported by this client")}}));
}

fn parse_models(result: &Value) -> (Value, Vec<ModelOption>) {
    // V3: configOptions[id=model].options; V2: models.availableModels.
    let config = result.get("configOptions").cloned().unwrap_or(Value::Null);
    let mut models = vec![];
    if let Some(model) = config.as_array().and_then(|a| a.iter().find(|o| o.get("id").and_then(Value::as_str) == Some("model"))) {
        for o in model.get("options").and_then(Value::as_array).into_iter().flatten() {
            models.push(ModelOption {
                id: o.get("value").and_then(Value::as_str).unwrap_or("").into(),
                label: o.get("name").and_then(Value::as_str).unwrap_or("").into(),
                description: o.get("description").and_then(Value::as_str).unwrap_or("").into(),
            });
        }
    }
    if models.is_empty() {
        for o in result.get("models").and_then(|m| m.get("availableModels")).and_then(Value::as_array).into_iter().flatten() {
            models.push(ModelOption {
                id: o.get("modelId").and_then(Value::as_str).unwrap_or("").into(),
                label: o.get("name").and_then(Value::as_str).unwrap_or("").into(),
                description: o.get("description").and_then(Value::as_str).unwrap_or("").into(),
            });
        }
    }
    (config, models)
}

fn current_model(result: &Value) -> Option<String> {
    if let Some(model) = result.get("configOptions").and_then(Value::as_array).and_then(|a| a.iter().find(|o| o.get("id").and_then(Value::as_str) == Some("model"))) {
        return model.get("currentValue").and_then(Value::as_str).map(str::to_string);
    }
    result.get("models").and_then(|m| m.get("currentModelId")).and_then(Value::as_str).map(str::to_string)
}

impl KiroAcp {
    /// Start a kiro-cli process and open a session in it: a new one, or
    /// (`load` = its native id) one kiro-cli persisted, through ACP's
    /// `session/load`, which replays its history first.
    fn open_session(&self, options: &SessionOptions, load: Option<&str>) -> HarnessResult<SessionRef> {
        let id = crate::domain::new_id();
        let proc = self.spawn(&options.cwd, &format!("{}-{id}", self.id), &options.env)?;
        let init = proc.call(
            "initialize",
            json!({"protocolVersion": 1, "clientCapabilities": {"fs": {"readTextFile": false, "writeTextFile": false}}, "clientInfo": {"name": "agents-pixel-dungeon-guild", "version": env!("CARGO_PKG_VERSION")}}),
            INIT_TIMEOUT,
        );
        let init = match init {
            Ok(v) => v,
            Err(err) => {
                proc.kill();
                return Err(err);
            }
        };
        if self.engine == Engine::V3 && init.pointer("/agentCapabilities/_meta/kiro/extensionMethods").is_none() {
            proc.kill();
            return Err(HarnessError::RuntimeFailed("kiro-cli did not start the v3 engine (no extensionMethods announced)".into()));
        }
        if load.is_some() && init.pointer("/agentCapabilities/loadSession").and_then(Value::as_bool) != Some(true) {
            proc.kill();
            return Err(HarnessError::UnsupportedCapability("resume_session"));
        }
        let mut params = json!({"cwd": options.cwd.display().to_string(), "mcpServers": []});
        if let Some(native) = load { params["sessionId"] = json!(native); }
        if self.engine == Engine::V3 && load.is_none() {
            let mut meta = serde_json::Map::new();
            if let Some(m) = &options.model_id { meta.insert("modelId".into(), json!(m)); }
            if let Some(mode) = &options.mode { meta.insert("modeId".into(), json!(mode)); }
            if !meta.is_empty() { params["_meta"] = json!({"kiro": meta}); }
        }
        let method = if load.is_some() { "session/load" } else { "session/new" };
        let created = match proc.call(method, params, SESSION_TIMEOUT) {
            Ok(v) => v,
            Err(err) => {
                proc.kill();
                return Err(err);
            }
        };
        let native = created.get("sessionId").and_then(Value::as_str).map(str::to_string).or_else(|| load.map(str::to_string));
        let Some(native) = native else {
            proc.kill();
            return Err(HarnessError::InvalidOutput(format!("{method} returned no sessionId")));
        };
        *proc.native_session.lock().unwrap() = Some(native.clone());
        let (config, models) = parse_models(&created);
        {
            let mut inner = proc.inner.lock().unwrap();
            inner.config_options = config;
            inner.models = models;
        }
        self.procs.lock().unwrap().insert(id.clone(), proc.clone());
        // Make the requested model and mode effective, and fail loudly if they are not.
        let session = SessionRef { id: id.clone(), native_id: Some(native.clone()) };
        if let Some(mode) = &options.mode {
            let current = created.pointer("/modes/currentModeId").and_then(Value::as_str);
            if current != Some(mode.as_str()) {
                proc.call("session/set_mode", json!({"sessionId": native, "modeId": mode}), CALL_TIMEOUT)?;
            }
        }
        if let Some(model) = &options.model_id {
            if current_model(&created).as_deref() != Some(model.as_str()) {
                self.set_model(&session, model)?;
            }
        }
        Ok(session)
    }
}

impl HarnessAdapter for KiroAcp {
    fn kind(&self) -> HarnessKind { HarnessId::named(self.id) }

    fn probe(&self) -> HarnessResult<Capabilities> {
        if !self.binary.exists() {
            return Err(HarnessError::RuntimeFailed(format!("{} not found ({})", self.program, self.binary.display())));
        }
        let output = Command::new(&self.binary).arg("--version").output().map_err(|e| HarnessError::RuntimeFailed(e.to_string()))?;
        let version = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let mut extensions = BTreeMap::new();
        extensions.insert("engine".into(), json!(match self.engine { Engine::V3 => "v3", Engine::V2 => "v2", Engine::Standard => "acp" }));
        extensions.insert("binary".into(), json!(self.binary.display().to_string()));
        Ok(Capabilities {
            adapter_version: ADAPTER_VERSION.into(),
            runtime_version: version,
            protocol_version: Some("acp-1".into()),
            transport: Transport::Acp,
            create_session: Support::Supported,
            // v3 announces loadSession and fork in initialize; v2 is not probed.
            resume_session: if self.engine == Engine::V3 { Support::Supported } else { Support::Unknown },
            cancel_turn: Support::Supported,
            structured_events: Support::Supported,
            permission_requests: Support::Supported,
            model_discovery: Support::Supported,
            model_switch: ModelSwitch::BetweenTurns,
            // Kiro's v3 sessions record their credits; plain ACP says nothing of spend.
            usage_reporting: match self.engine { Engine::V3 => Support::Supported, Engine::V2 => Support::Unknown, Engine::Standard => Support::Unsupported },
            native_fork: if self.engine == Engine::V3 { Support::Supported } else { Support::Unknown },
            mcp: Support::Supported,
            subagents: Support::Unknown,
            plan_mode: if self.engine == Engine::V3 { Support::Supported } else { Support::Unknown },
            screenshots: Support::Unsupported,
            steering: Support::Unsupported,
            max_concurrent_sessions: None,
            extensions,
        })
    }

    fn create_session(&self, options: &SessionOptions) -> HarnessResult<SessionRef> {
        self.open_session(options, None)
    }

    fn resume_session(&self, options: &SessionOptions, native_id: &str) -> HarnessResult<SessionRef> {
        self.open_session(options, Some(native_id))
    }

    fn prompt(&self, session: &SessionRef, request_id: &str, text: &str) -> HarnessResult<TurnHandle> {
        let proc = self.proc_for(session)?;
        let native = proc.native()?;
        let (ev_tx, ev_rx) = channel();
        let (res_tx, res_rx) = channel();
        {
            let mut inner = proc.inner.lock().unwrap();
            if inner.turn.is_some() { return Err(HarnessError::RuntimeFailed("a turn is already running in this session".into())); }
            inner.turn = Some(ev_tx);
            inner.tools.clear();
        }
        let params = json!({"sessionId": native, "prompt": [{"type": "text", "text": text}]});
        let (tx, rx) = channel();
        let id = {
            let mut inner = proc.inner.lock().unwrap();
            inner.next_id += 1;
            let id = inner.next_id;
            inner.waiting.insert(id, tx);
            id
        };
        if let Err(err) = proc.write(&json!({"jsonrpc": "2.0", "id": id, "method": "session/prompt", "params": params})) {
            proc.inner.lock().unwrap().turn = None;
            return Err(err);
        }
        let proc_for_turn = proc.clone();
        std::thread::Builder::new()
            .name("kiro-acp-turn".into())
            .spawn(move || {
                let outcome = match rx.recv() {
                    Ok(Ok(result)) => {
                        let stop = result.get("stopReason").and_then(Value::as_str).unwrap_or("end_turn").to_string();
                        if stop == "cancelled" { TurnOutcome::Cancelled } else { TurnOutcome::Completed { stop_reason: stop } }
                    }
                    Ok(Err(error)) => TurnOutcome::Failed { reason: classify(&error).to_string() },
                    Err(_) => TurnOutcome::Failed { reason: "TRANSPORT_LOST: the agent ended before the turn finished".into() },
                };
                proc_for_turn.inner.lock().unwrap().turn = None;
                let _ = res_tx.send(outcome);
            })
            .map_err(|e| HarnessError::RuntimeFailed(e.to_string()))?;
        Ok(TurnHandle { turn_id: format!("turn-{request_id}"), events: ev_rx, result: res_rx })
    }

    fn interrupt(&self, session: &SessionRef) -> HarnessResult<()> {
        let proc = self.proc_for(session)?;
        let native = proc.native()?;
        proc.notify("session/cancel", json!({"sessionId": native}))
    }

    fn stop(&self, session: &SessionRef) -> HarnessResult<bool> {
        let Some(proc) = self.procs.lock().unwrap().remove(&session.id) else { return Ok(true) };
        if let Ok(native) = proc.native() {
            let _ = proc.call("session/close", json!({"sessionId": native}), Duration::from_secs(5));
        }
        Ok(proc.kill())
    }

    fn list_models(&self, session: Option<&SessionRef>) -> HarnessResult<Vec<ModelOption>> {
        if let Some(session) = session {
            let proc = self.proc_for(session)?;
            return Ok(proc.inner.lock().unwrap().models.clone());
        }
        // No session: open a throwaway one in the guild's own folder.
        let cwd = crate::paths::home().join("probe");
        let session = self.create_session(&SessionOptions { cwd, model_id: None, mode: None, role_prompt: String::new(), env: vec![] })?;
        let models = self.list_models(Some(&session));
        let _ = self.stop(&session);
        models
    }

    fn set_model(&self, session: &SessionRef, model_id: &str) -> HarnessResult<String> {
        let proc = self.proc_for(session)?;
        let native = proc.native()?;
        let result = match self.engine {
            Engine::V3 => proc.call("session/set_config_option", json!({"sessionId": native, "configId": "model", "value": model_id}), CALL_TIMEOUT)?,
            Engine::V2 => proc.call("session/set_model", json!({"sessionId": native, "modelId": model_id}), CALL_TIMEOUT)?,
            // The model as a config option when the session announced it so, else ACP's own method.
            Engine::Standard => {
                let as_option = proc.inner.lock().unwrap().config_options.as_array().is_some_and(|a| a.iter().any(|o| o.get("id").and_then(Value::as_str) == Some("model")));
                if as_option { proc.call("session/set_config_option", json!({"sessionId": native, "configId": "model", "value": model_id}), CALL_TIMEOUT)? }
                else { proc.call("session/set_model", json!({"sessionId": native, "modelId": model_id}), CALL_TIMEOUT)? }
            }
        };
        let effective = current_model(&result).unwrap_or_else(|| model_id.to_string());
        if effective != model_id {
            return Err(HarnessError::ModelUnavailable(format!("asked for {model_id}, provider kept {effective}")));
        }
        Ok(effective)
    }

    fn respond_permission(&self, session: &SessionRef, request_id: &str, option_id: Option<&str>) -> HarnessResult<()> {
        let proc = self.proc_for(session)?;
        let jsonrpc_id = proc.inner.lock().unwrap().permissions.remove(request_id);
        let Some(jsonrpc_id) = jsonrpc_id else { return Err(HarnessError::InvalidOutput(format!("no pending permission {request_id}"))) };
        let outcome = match option_id {
            Some(option) => json!({"outcome": "selected", "optionId": option}),
            None => json!({"outcome": "cancelled"}),
        };
        proc.write(&json!({"jsonrpc": "2.0", "id": jsonrpc_id, "result": {"outcome": outcome}}))
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.log_path.as_path();
        crate::platform::terminate_tree(self.pgid, false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An agent that speaks plain ACP, as `agy acp` is documented to: no
    /// Kiro extensions, the models in `models.availableModels`.
    const PLAIN_ACP_AGENT: &str = r#"#!/usr/bin/env python3
import json, sys
def say(m):
    sys.stdout.write(json.dumps(m) + "\n"); sys.stdout.flush()
assert sys.argv[1:] == ["acp"], sys.argv
for line in sys.stdin:
    m = json.loads(line); method = m.get("method"); i = m.get("id")
    if method == "initialize": say({"jsonrpc": "2.0", "id": i, "result": {"protocolVersion": 1, "agentCapabilities": {"loadSession": False}}})
    elif method == "session/new": say({"jsonrpc": "2.0", "id": i, "result": {"sessionId": "conv-1", "models": {"currentModelId": "gemini-a", "availableModels": [{"modelId": "gemini-a", "name": "A"}, {"modelId": "gemini-b", "name": "B"}]}}})
    elif method == "session/set_model": say({"jsonrpc": "2.0", "id": i, "result": {}})
    elif method == "session/prompt":
        prompt = i
        say({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "conv-1", "update": {"sessionUpdate": "tool_call", "toolCallId": "t1", "title": "run_command", "kind": "execute", "rawInput": {"CommandLine": "cargo test"}}}})
        say({"jsonrpc": "2.0", "id": 900, "method": "session/request_permission", "params": {"sessionId": "conv-1", "toolCall": {"toolCallId": "t1", "title": "run_command"}, "options": [{"optionId": "yes", "name": "Allow", "kind": "allow_once"}]}})
    elif i == 900 and method is None:
        say({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "conv-1", "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "chose " + m["result"]["outcome"]["optionId"]}}}})
        say({"jsonrpc": "2.0", "id": prompt, "result": {"stopReason": "end_turn"}})
    elif i is not None: say({"jsonrpc": "2.0", "id": i, "result": {}})
"#;

    #[test]
    fn antigravity_permissions_read_as_the_policy_expects() {
        // As agy 1.5.32 sends them.
        let edit = json!({"toolCallId": "c1", "kind": "edit", "title": "File calc.py", "rawInput": {"Path": "/w/calc.py", "Replacement": "x", "Target": "y"}});
        let (title, detail) = (permission_title(&edit), permission_detail(&edit, &HashMap::new()));
        assert_eq!(title, "Edit File: calc.py");
        assert_eq!(crate::policy::decide_request(&title, &detail, &[], "/w"), crate::policy::Verdict::Allow, "an edit inside the worktree needs nobody");
        assert_eq!(crate::policy::decide_request(&title, &detail, &[], "/elsewhere"), crate::policy::Verdict::Ask, "outside it, it asks");
        let run = json!({"toolCallId": "c2", "kind": "execute", "title": "ls -la", "rawInput": {"CommandLine": "ls -la", "WaitMsBeforeAsync": 5000}});
        assert_eq!(crate::policy::command_of(&permission_title(&run), &permission_detail(&run, &HashMap::new())).as_deref(), Some("ls -la"));
        let danger = json!({"toolCallId": "c3", "kind": "execute", "title": "ls", "rawInput": {"CommandLine": "git push --force"}});
        assert_ne!(crate::policy::decide_request(&permission_title(&danger), &permission_detail(&danger, &HashMap::new()), &[], "/w"), crate::policy::Verdict::Allow, "the command judged is the one that runs, not the title");
        // Kiro's requests stay as they were.
        let kiro = json!({"toolCallId": "k1", "kind": "edit", "title": "Write File", "rawInput": {"path": "a.txt"}});
        assert_eq!(permission_title(&kiro), "Write File");
    }

    #[cfg(unix)]
    #[test]
    fn antigravity_runs_as_plain_acp_with_its_model_and_its_permissions() {
        use std::os::unix::fs::PermissionsExt;
        if crate::platform::which("python3").is_none() { return; }
        let _guard = crate::paths::test_lock().lock().unwrap_or_else(|e| e.into_inner());
        let dir = crate::workspaces::tempdir::TempDir::new("guild-agy");
        std::env::set_var("HPD_GUILD_HOME", dir.path().join("home").display().to_string());
        let agent = dir.path().join("agy");
        std::fs::write(&agent, PLAIN_ACP_AGENT).unwrap();
        std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755)).unwrap();
        let adapter = KiroAcp { binary: agent, ..KiroAcp::antigravity() };
        assert_eq!(adapter.kind(), HarnessId::named("antigravity"));
        let options = SessionOptions { cwd: dir.path().join("work"), model_id: Some("gemini-b".into()), mode: None, role_prompt: String::new(), env: vec![] };
        let session = adapter.create_session(&options).expect("a plain ACP agent opens a session, with no Kiro engine to announce");
        assert_eq!(session.native_id.as_deref(), Some("conv-1"));
        assert_eq!(adapter.list_models(Some(&session)).unwrap().iter().map(|m| m.id.clone()).collect::<Vec<_>>(), ["gemini-a", "gemini-b"]);
        assert!(matches!(adapter.resume_session(&options, "conv-1"), Err(HarnessError::UnsupportedCapability(_))), "an agent that announces no loadSession is not resumed");
        let turn = adapter.prompt(&session, "r1", "run the tests").unwrap();
        let mut text = String::new();
        let wait = Duration::from_secs(20);
        loop {
            match turn.events.recv_timeout(wait).expect("the turn says something") {
                HarnessEvent::PermissionRequested { request_id, title, detail, options } => {
                    assert_eq!((title.as_str(), options[0].id.as_str()), ("run_command", "yes"));
                    assert_eq!(crate::policy::command_of(&title, &detail).as_deref(), Some("cargo test"), "the detail is the command of the call it names, in the guild's words: {detail}");
                    adapter.respond_permission(&session, &request_id, Some("yes")).unwrap();
                }
                HarnessEvent::Text(t) => { text.push_str(&t); break; }
                _ => {}
            }
        }
        assert_eq!(text, "chose yes");
        assert_eq!(turn.result.recv_timeout(wait).unwrap(), TurnOutcome::Completed { stop_reason: "end_turn".into() });
        assert!(adapter.stop(&session).unwrap());
    }

    #[test]
    fn models_come_from_v3_config_options_or_v2_model_list() {
        let v3 = json!({"configOptions": [{"id": "model", "currentValue": "auto", "options": [{"value": "auto", "name": "auto"}, {"value": "claude-sonnet-5.5", "name": "claude-sonnet-5.5"}]}]});
        let (_, models) = parse_models(&v3);
        assert_eq!(models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["auto", "claude-sonnet-5.5"]);
        assert_eq!(current_model(&v3).as_deref(), Some("auto"));
        let v2 = json!({"models": {"currentModelId": "auto", "availableModels": [{"modelId": "gpt-5.6-sol", "name": "gpt-5.6-sol"}]}});
        let (_, models) = parse_models(&v2);
        assert_eq!(models[0].id, "gpt-5.6-sol");
    }

    #[test]
    fn a_permission_carries_the_input_of_the_tool_call_it_names() {
        // As kiro-cli 2.x sends them: the path and text come with the tool call, the request has only its id.
        let (tx, rx) = std::sync::mpsc::channel();
        let inner: Arc<Mutex<Inner>> = Arc::default();
        inner.lock().unwrap().turn = Some(tx);
        let call = json!({"jsonrpc": "2.0", "method": "session/update", "params": {"update": {"sessionUpdate": "tool_call", "toolCallId": "t1", "title": "Write File", "kind": "edit",
            "rawInput": {"path": "/wt/a1/notes/hello.txt", "text": "hi"}, "locations": [{"path": "/wt/a1/notes/hello.txt"}]}}});
        handle_notification("session/update", &call, &inner);
        assert!(matches!(rx.try_recv(), Ok(HarnessEvent::Tool { .. })));
        let request = json!({"toolCallId": "t1", "status": "pending", "title": "Write File"});
        let detail = permission_detail(&request, &inner.lock().unwrap().inputs);
        assert_eq!(serde_json::from_str::<Value>(&detail).unwrap()["path"], "/wt/a1/notes/hello.txt");
        assert_eq!(crate::policy::decide_request("Write File", &detail, &[], "/wt/a1"), crate::policy::Verdict::Allow);
        assert_eq!(permission_detail(&json!({"toolCallId": "unknown", "title": "x"}), &inner.lock().unwrap().inputs), "");
    }

    #[test]
    fn v3_credits_are_summed_per_workspace_and_month() {
        let home = std::env::temp_dir().join(format!("kiro-credits-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let make = |hash: &str, id: &str, folder: &str, lines: &[&str]| {
            let dir = home.join(".kiro/sessions").join(hash).join(id);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("session.json"), json!({"workspacePaths": [folder]}).to_string()).unwrap();
            std::fs::write(dir.join("messages.jsonl"), lines.join("\n")).unwrap();
        };
        let turn = |ts: &str, usage: f64| json!({"timestamp": ts, "payload": {"type": "usage_summary", "promptTurnSummaries": [{"usage": usage}, {"usage": 0.5}]}}).to_string();
        make("h1", "sess_a", "/wt/a1", &[&turn("2026-10-08T12:00:00Z", 1.0), &turn("2026-09-08T12:00:00Z", 4.0)]);
        make("h2", "sess_b", "/wt/b2", &[&turn("2026-10-09T12:00:00Z", 2.0)]);
        assert_eq!(v3_credits(&home, Some("/wt/a1"), None), (6.0, 2));
        assert_eq!(v3_credits(&home, Some("/wt/a1"), Some("2026-10")), (1.5, 1));
        assert_eq!(v3_credits(&home, None, Some("2026-10")), (4.0, 2));
        // Read again: a turn half written waits, and counts once when whole.
        let log = home.join(".kiro/sessions/h2/sess_b/messages.jsonl");
        let append = |text: &str| std::fs::OpenOptions::new().append(true).open(&log).unwrap().write_all(text.as_bytes()).unwrap();
        let next = turn("2026-10-10T12:00:00Z", 3.0);
        append(&format!("\n{}", &next[..40]));
        assert_eq!(v3_credits(&home, None, Some("2026-10")), (4.0, 2));
        append(&format!("{}\n", &next[40..]));
        assert_eq!(v3_credits(&home, None, Some("2026-10")), (7.5, 3));
        // Rewritten shorter: counted from the start.
        std::fs::write(&log, turn("2026-10-11T12:00:00Z", 1.0)).unwrap();
        assert_eq!(v3_credits(&home, None, Some("2026-10")), (3.0, 2));
        // Nothing written since the month began: nothing to count.
        assert_eq!(v3_credits(&home, None, Some("2999-01")), (0.0, 0));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn tool_kinds_map_to_room_actions() {
        assert_eq!(action_for_tool("edit", "write_file"), "forge");
        assert_eq!(action_for_tool("execute", "bash"), "brew");
        assert_eq!(action_for_tool("other", "Delegate to subagent"), "summon");
        assert_eq!(action_for_tool("other", "something"), "type");
    }
}

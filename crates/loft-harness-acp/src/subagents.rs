//! Live Antigravity subagent tracking from local session transcripts.
//!
//! `agy acp` emits `tool_call` + immediate `tool_call_update(completed)` for
//! `invoke_subagent` with no output and no child `session/update` stream.
//! Meanwhile `agy` writes both the parent's and each subagent's steps live to
//! `<home>/.gemini/antigravity-cli/brain/<session_id>/.system_generated/logs/transcript_full.jsonl`
//! (and `transcript.jsonl`). Tailing those files gives Agentloft live running
//! state, tool steps, reports, and reopen support for Antigravity subagents.

use loft_harness::{HarnessEvent, ToolResult};
use loft_protocol::{ItemBody, ItemStatus, ToolKind};
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::File;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};

/// Cap individual child tool outputs read from `transcript_full.jsonl` so a
/// huge file read never bloats thread state.
const MAX_TOOL_OUTPUT_BYTES: usize = 64 * 1024;

/// Marker `agy` writes into the parent transcript's `GENERIC` tool result
/// immediately after an `invoke_subagent` call.
const CREATED_SUBAGENT_MARKER: &str = "Created the following subagent:";

/// Signals forwarded from [`crate::translate::Translator`] to [`SubagentWatcher`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SubagentNotice {
    SessionReady {
        session_id: String,
        resumed: bool,
    },
    Launched {
        tool_call_id: String,
        role: String,
        prompt: String,
    },
    LaunchFailed {
        tool_call_id: String,
    },
    SentMessage {
        recipient: String,
    },
    Killed {
        /// `None` means `kill_all`.
        conversation_ids: Option<Vec<String>>,
    },
    TurnStarted,
    TurnEnded {
        /// True on `agy >= 1.5.16` when a turn finished normally (so the CLI
        /// waited for subagents before returning `end_turn`).
        waits_for_subagents: bool,
    },
}

/// Locate Antigravity's `brain/` directory from the session environment.
pub(crate) fn antigravity_brain_dir(env: &HashMap<String, String>) -> Option<PathBuf> {
    if let Some(dir) = env
        .get("AGENTLOFT_ANTIGRAVITY_BRAIN_DIR")
        .filter(|s| !s.trim().is_empty())
    {
        return Some(PathBuf::from(dir));
    }
    let home = env
        .get("HOME")
        .or_else(|| env.get("USERPROFILE"))
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .or_else(|| std::env::var_os("USERPROFILE"))
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
        })?;
    Some(home.join(".gemini").join("antigravity-cli").join("brain"))
}

/// Tail a JSONL file by byte offset, only parsing complete `\n`-terminated lines.
struct LineTailer {
    paths: Vec<PathBuf>,
    chosen: Option<PathBuf>,
    offset: u64,
}

impl LineTailer {
    fn new(paths: Vec<PathBuf>) -> Self {
        Self {
            paths,
            chosen: None,
            offset: 0,
        }
    }

    fn for_session(brain_dir: &Path, session_id: &str) -> Self {
        let logs = brain_dir
            .join(session_id)
            .join(".system_generated")
            .join("logs");
        Self::new(vec![
            logs.join("transcript_full.jsonl"),
            logs.join("transcript.jsonl"),
        ])
    }

    fn for_child(brain_dir: &Path, conv_id: &str, log_uri: Option<&str>) -> Self {
        let mut paths = Vec::new();
        if let Some(p) = log_uri.and_then(decode_file_uri) {
            if let Some(parent) = p.parent() {
                let full = parent.join("transcript_full.jsonl");
                if full != p {
                    paths.push(full);
                }
            }
            paths.push(p);
        }
        let logs = brain_dir
            .join(conv_id)
            .join(".system_generated")
            .join("logs");
        let full = logs.join("transcript_full.jsonl");
        if !paths.contains(&full) {
            paths.push(full);
        }
        let compact = logs.join("transcript.jsonl");
        if !paths.contains(&compact) {
            paths.push(compact);
        }
        Self::new(paths)
    }

    fn found(&self) -> bool {
        self.chosen.is_some()
    }

    fn choose(&mut self) -> Option<&Path> {
        if self.chosen.is_none() {
            for p in &self.paths {
                if p.is_file() {
                    self.chosen = Some(p.clone());
                    break;
                }
            }
        }
        self.chosen.as_deref()
    }

    fn seek_to_end(&mut self) {
        let Some(path) = self.choose() else {
            return;
        };
        if let Ok(meta) = std::fs::metadata(path) {
            self.offset = meta.len();
        }
    }

    fn read_entries(&mut self) -> Vec<Value> {
        let Some(path) = self.choose().map(Path::to_path_buf) else {
            return Vec::new();
        };
        let Ok(mut file) = File::open(&path) else {
            return Vec::new();
        };
        let Ok(meta) = file.metadata() else {
            return Vec::new();
        };
        let len = meta.len();
        if len < self.offset {
            self.offset = 0;
        }
        if len == self.offset {
            return Vec::new();
        }
        if file.seek(SeekFrom::Start(self.offset)).is_err() {
            return Vec::new();
        }
        let mut buf = Vec::new();
        if file.read_to_end(&mut buf).is_err() || buf.is_empty() {
            return Vec::new();
        }
        let Some(last_nl) = buf.iter().rposition(|&b| b == b'\n') else {
            return Vec::new();
        };
        self.offset += (last_nl + 1) as u64;
        let mut entries = Vec::new();
        for raw in buf[..=last_nl].split(|&b| b == b'\n') {
            let line = raw.strip_suffix(b"\r").unwrap_or(raw);
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            if let Ok(v) = serde_json::from_slice::<Value>(line) {
                entries.push(v);
            }
        }
        entries
    }
}

struct PendingLaunch {
    tool_call_id: String,
    role: String,
    prompt: String,
}

struct DiscoveredSubagent {
    conversation_id: String,
    log_uri: Option<String>,
    role: String,
    prompt: String,
}

struct ParentPendingTool {
    name: String,
    args: Map<String, Value>,
}

struct ChildPendingTool {
    native_id: String,
    emit: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SubagentState {
    Running,
    Completed,
    Killed,
}

struct TrackedSubagent {
    tool_call_id: String,
    tailer: LineTailer,
    state: SubagentState,
    pending_tools: VecDeque<ChildPendingTool>,
    report_sent: Option<String>,
    parent_received_report: Option<String>,
    last_assistant_text: Option<String>,
    next_step_seq: u64,
}

/// Watches an Antigravity session's parent and child `transcript*.jsonl` files
/// and translates subagent steps and lifecycle into [`HarnessEvent`]s.
pub(crate) struct SubagentWatcher {
    brain_dir: PathBuf,
    cwd: String,
    parent_session_id: Option<String>,
    parent_tailer: Option<LineTailer>,
    parent_pending_tools: VecDeque<ParentPendingTool>,
    unmatched_launches: VecDeque<PendingLaunch>,
    unmatched_discovered: VecDeque<DiscoveredSubagent>,
    subagents: HashMap<String, TrackedSubagent>,
    subagent_order: Vec<String>,
    seen_conversations: HashSet<String>,
    turn_active: bool,
    /// Set when the parent sends a message to a known subagent, ensuring at
    /// least one follow-up poll even if the turn ends right away.
    pending_message_check: bool,
}

impl SubagentWatcher {
    pub(crate) fn new(brain_dir: PathBuf, cwd: String) -> Self {
        Self {
            brain_dir,
            cwd,
            parent_session_id: None,
            parent_tailer: None,
            parent_pending_tools: VecDeque::new(),
            unmatched_launches: VecDeque::new(),
            unmatched_discovered: VecDeque::new(),
            subagents: HashMap::new(),
            subagent_order: Vec::new(),
            seen_conversations: HashSet::new(),
            turn_active: false,
            pending_message_check: false,
        }
    }

    pub(crate) fn on_notice(&mut self, notice: SubagentNotice) -> Vec<HarnessEvent> {
        match notice {
            SubagentNotice::SessionReady {
                session_id,
                resumed,
            } => {
                self.parent_session_id = Some(session_id.clone());
                let mut tailer = LineTailer::for_session(&self.brain_dir, &session_id);
                if resumed {
                    tailer.seek_to_end();
                }
                self.parent_tailer = Some(tailer);
                self.poll()
            }
            SubagentNotice::Launched {
                tool_call_id,
                role,
                prompt,
            } => {
                self.unmatched_launches.push_back(PendingLaunch {
                    tool_call_id,
                    role,
                    prompt,
                });
                self.pair_discovered();
                self.poll()
            }
            SubagentNotice::LaunchFailed { tool_call_id } => {
                self.unmatched_launches
                    .retain(|l| l.tool_call_id != tool_call_id);
                Vec::new()
            }
            SubagentNotice::SentMessage { recipient } => {
                if self.subagents.contains_key(&recipient) {
                    self.pending_message_check = true;
                }
                self.poll()
            }
            SubagentNotice::Killed { conversation_ids } => {
                // Poll first so subagents that already finished before being
                // cleaned up keep their Completed status and report.
                let mut out = self.poll();
                match conversation_ids {
                    Some(ids) => {
                        for cid in ids {
                            if let Some(sub) = self.subagents.get_mut(&cid) {
                                out.extend(kill_subagent(sub));
                            }
                        }
                    }
                    None => {
                        for cid in &self.subagent_order {
                            if let Some(sub) = self.subagents.get_mut(cid) {
                                out.extend(kill_subagent(sub));
                            }
                        }
                        for launch in self.unmatched_launches.drain(..) {
                            out.push(HarnessEvent::ItemCompleted {
                                native_id: launch.tool_call_id,
                                body: None,
                                tool_result: Some(ToolResult {
                                    output: String::new(),
                                    is_error: false,
                                    images: Vec::new(),
                                }),
                                status: ItemStatus::Declined,
                            });
                        }
                    }
                }
                out
            }
            SubagentNotice::TurnStarted => {
                self.turn_active = true;
                Vec::new()
            }
            SubagentNotice::TurnEnded {
                waits_for_subagents,
            } => {
                let mut out = self.poll();
                self.turn_active = false;
                // Fallback when running in an environment where Antigravity's
                // brain directory isn't readable: don't leave unmatched
                // subagent cards spinning forever after `end_turn`.
                let parent_found = self.parent_tailer.as_ref().is_some_and(LineTailer::found);
                if waits_for_subagents && !parent_found && !self.unmatched_launches.is_empty() {
                    for launch in self.unmatched_launches.drain(..) {
                        out.push(HarnessEvent::ItemCompleted {
                            native_id: launch.tool_call_id,
                            body: None,
                            tool_result: Some(ToolResult {
                                output: String::new(),
                                is_error: false,
                                images: Vec::new(),
                            }),
                            status: ItemStatus::Completed,
                        });
                    }
                }
                out
            }
        }
    }

    /// Whether there is active or pending subagent work worth polling for.
    pub(crate) fn needs_poll(&self) -> bool {
        !self.unmatched_launches.is_empty()
            || self.pending_message_check
            || self
                .subagents
                .values()
                .any(|s| s.state == SubagentState::Running)
            || (self.turn_active && !self.subagents.is_empty())
    }

    pub(crate) fn poll(&mut self) -> Vec<HarnessEvent> {
        self.pending_message_check = false;
        self.poll_parent();
        self.pair_discovered();
        let mut out = Vec::new();
        let parent_id = self.parent_session_id.clone();
        let cwd = self.cwd.clone();
        for cid in &self.subagent_order {
            if let Some(sub) = self.subagents.get_mut(cid) {
                poll_child(sub, parent_id.as_deref(), &cwd, &mut out);
            }
        }
        out
    }

    fn poll_parent(&mut self) {
        let entries = match self.parent_tailer.as_mut() {
            Some(tailer) => tailer.read_entries(),
            None => return,
        };
        for entry in entries {
            match entry.get("type").and_then(Value::as_str) {
                Some("PLANNER_RESPONSE") => {
                    if let Some(calls) = entry.get("tool_calls").and_then(Value::as_array) {
                        for tc in calls {
                            let name = tc
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_owned();
                            let args = decode_transcript_args(tc.get("args"));
                            self.parent_pending_tools
                                .push_back(ParentPendingTool { name, args });
                        }
                    }
                }
                Some("GENERIC") => {
                    let pending = self.parent_pending_tools.pop_front();
                    let content = entry
                        .get("content")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if let Some((conv_id, log_uri)) = parse_created_subagent(content)
                        && self.seen_conversations.insert(conv_id.clone())
                    {
                        let (role, prompt) = match pending {
                            Some(p) if p.name == "invoke_subagent" => (
                                str_in_map(&p.args, &["Role", "role"]).unwrap_or_default(),
                                str_in_map(&p.args, &["Prompt", "prompt"]).unwrap_or_default(),
                            ),
                            _ => (String::new(), String::new()),
                        };
                        self.unmatched_discovered.push_back(DiscoveredSubagent {
                            conversation_id: conv_id,
                            log_uri,
                            role,
                            prompt,
                        });
                    }
                }
                Some("SYSTEM_MESSAGE") => {
                    if let Some(content) = entry.get("content").and_then(Value::as_str)
                        && let Some((sender, msg)) = parse_system_message(content)
                        && let Some(sub) = self.subagents.get_mut(&sender)
                    {
                        sub.parent_received_report = Some(msg);
                    }
                }
                _ => {}
            }
        }
    }

    fn pair_discovered(&mut self) {
        while let Some(disc) = self.unmatched_discovered.front() {
            if self.unmatched_launches.is_empty() {
                break;
            }
            let idx = find_launch_match(&self.unmatched_launches, disc).unwrap_or(0);
            let launch = self
                .unmatched_launches
                .remove(idx)
                .expect("index within bounds");
            let disc = self
                .unmatched_discovered
                .pop_front()
                .expect("front checked");
            let tailer = LineTailer::for_child(
                &self.brain_dir,
                &disc.conversation_id,
                disc.log_uri.as_deref(),
            );
            let cid = disc.conversation_id.clone();
            self.subagent_order.push(cid.clone());
            self.subagents.insert(
                cid,
                TrackedSubagent {
                    tool_call_id: launch.tool_call_id,
                    tailer,
                    state: SubagentState::Running,
                    pending_tools: VecDeque::new(),
                    report_sent: None,
                    parent_received_report: None,
                    last_assistant_text: None,
                    next_step_seq: 0,
                },
            );
        }
    }
}

fn find_launch_match(
    launches: &VecDeque<PendingLaunch>,
    disc: &DiscoveredSubagent,
) -> Option<usize> {
    if !disc.role.is_empty()
        && !disc.prompt.is_empty()
        && let Some(i) = launches
            .iter()
            .position(|l| l.role == disc.role && l.prompt == disc.prompt)
    {
        return Some(i);
    }
    if !disc.role.is_empty()
        && let Some(i) = launches.iter().position(|l| l.role == disc.role)
    {
        return Some(i);
    }
    if !disc.prompt.is_empty()
        && let Some(i) = launches.iter().position(|l| l.prompt == disc.prompt)
    {
        return Some(i);
    }
    None
}

fn kill_subagent(sub: &mut TrackedSubagent) -> Vec<HarnessEvent> {
    if sub.state != SubagentState::Running {
        return Vec::new();
    }
    let mut out = Vec::new();
    while let Some(pending) = sub.pending_tools.pop_front() {
        if pending.emit {
            out.push(HarnessEvent::ItemCompleted {
                native_id: pending.native_id,
                body: None,
                tool_result: None,
                status: ItemStatus::Declined,
            });
        }
    }
    out.push(HarnessEvent::ItemCompleted {
        native_id: sub.tool_call_id.clone(),
        body: None,
        tool_result: Some(ToolResult {
            output: String::new(),
            is_error: false,
            images: Vec::new(),
        }),
        status: ItemStatus::Declined,
    });
    sub.state = SubagentState::Killed;
    out
}

fn poll_child(
    sub: &mut TrackedSubagent,
    parent_session_id: Option<&str>,
    cwd: &str,
    out: &mut Vec<HarnessEvent>,
) {
    let entries = sub.tailer.read_entries();
    for entry in entries {
        let step_index = entry
            .get("step_index")
            .and_then(Value::as_u64)
            .unwrap_or(sub.next_step_seq);
        sub.next_step_seq = sub.next_step_seq.max(step_index + 1);
        match entry.get("type").and_then(Value::as_str) {
            Some("SYSTEM_MESSAGE") => {
                // Step 0 is the initial prompt from `invoke_subagent`.
                if step_index > 0 && sub.state == SubagentState::Completed {
                    reopen_subagent(sub, out);
                }
            }
            Some("PLANNER_RESPONSE") => {
                if sub.state == SubagentState::Completed {
                    reopen_subagent(sub, out);
                }
                if let Some(thinking) = entry
                    .get("thinking")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let native_id = format!("{}:s{step_index}:think", sub.tool_call_id);
                    let body = ItemBody::Reasoning {
                        text: thinking.to_owned(),
                    };
                    out.push(HarnessEvent::ItemStarted {
                        native_id: native_id.clone(),
                        body: body.clone(),
                        parent: Some(sub.tool_call_id.clone()),
                    });
                    out.push(HarnessEvent::ItemCompleted {
                        native_id,
                        body: Some(body),
                        tool_result: None,
                        status: ItemStatus::Completed,
                    });
                }
                let content = entry
                    .get("content")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if let Some(text) = content {
                    let native_id = format!("{}:s{step_index}:msg", sub.tool_call_id);
                    let body = ItemBody::AssistantMessage {
                        text: text.to_owned(),
                    };
                    out.push(HarnessEvent::ItemStarted {
                        native_id: native_id.clone(),
                        body: body.clone(),
                        parent: Some(sub.tool_call_id.clone()),
                    });
                    out.push(HarnessEvent::ItemCompleted {
                        native_id,
                        body: Some(body),
                        tool_result: None,
                        status: ItemStatus::Completed,
                    });
                    sub.last_assistant_text = Some(text.to_owned());
                }
                let calls = entry
                    .get("tool_calls")
                    .and_then(Value::as_array)
                    .filter(|a| !a.is_empty());
                if let Some(calls) = calls {
                    for (idx, tc) in calls.iter().enumerate() {
                        let name = tc.get("name").and_then(Value::as_str).unwrap_or("tool");
                        let args = decode_transcript_args(tc.get("args"));
                        let native_id = format!("{}:s{step_index}:t{idx}", sub.tool_call_id);
                        if name == "send_message" {
                            let recipient = str_in_map(&args, &["Recipient", "recipient"]);
                            let to_parent = match (recipient.as_deref(), parent_session_id) {
                                (Some(r), Some(p)) => r == p,
                                (Some(_), None) => true,
                                _ => false,
                            };
                            if to_parent {
                                if let Some(msg) = str_in_map(&args, &["Message", "message"])
                                    .filter(|s| !s.trim().is_empty())
                                {
                                    sub.report_sent = Some(msg);
                                }
                                sub.pending_tools.push_back(ChildPendingTool {
                                    native_id,
                                    emit: false,
                                });
                                continue;
                            }
                        }
                        let body = transcript_tool_body(name, &args, cwd);
                        out.push(HarnessEvent::ItemStarted {
                            native_id: native_id.clone(),
                            body,
                            parent: Some(sub.tool_call_id.clone()),
                        });
                        sub.pending_tools.push_back(ChildPendingTool {
                            native_id,
                            emit: true,
                        });
                    }
                } else {
                    // Terminal planner response for this round: finish any
                    // dangling child tools and close the subagent item.
                    let failed = entry.get("status").and_then(Value::as_str) == Some("ERROR")
                        || entry.get("error").is_some();
                    while let Some(pending) = sub.pending_tools.pop_front() {
                        if pending.emit {
                            out.push(HarnessEvent::ItemCompleted {
                                native_id: pending.native_id,
                                body: None,
                                tool_result: None,
                                status: if failed {
                                    ItemStatus::Failed
                                } else {
                                    ItemStatus::Completed
                                },
                            });
                        }
                    }
                    let error_text = entry
                        .get("error")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    let report = sub
                        .report_sent
                        .take()
                        .or_else(|| sub.parent_received_report.take())
                        .or(if failed { error_text } else { None })
                        .or_else(|| sub.last_assistant_text.clone())
                        .unwrap_or_default();
                    out.push(HarnessEvent::ItemCompleted {
                        native_id: sub.tool_call_id.clone(),
                        body: None,
                        tool_result: Some(ToolResult {
                            output: cap_output(&report),
                            is_error: failed,
                            images: Vec::new(),
                        }),
                        status: if failed {
                            ItemStatus::Failed
                        } else {
                            ItemStatus::Completed
                        },
                    });
                    sub.state = SubagentState::Completed;
                }
            }
            Some("GENERIC") => {
                if let Some(pending) = sub.pending_tools.pop_front()
                    && pending.emit
                {
                    let failed = entry.get("status").and_then(Value::as_str) == Some("ERROR")
                        || entry.get("error").is_some();
                    let output = clean_generic_content(
                        entry.get("content").and_then(Value::as_str),
                        entry.get("error").and_then(Value::as_str),
                    );
                    out.push(HarnessEvent::ItemCompleted {
                        native_id: pending.native_id,
                        body: None,
                        tool_result: Some(ToolResult {
                            output: cap_output(&output),
                            is_error: failed,
                            images: Vec::new(),
                        }),
                        status: if failed {
                            ItemStatus::Failed
                        } else {
                            ItemStatus::Completed
                        },
                    });
                }
            }
            _ => {}
        }
    }
}

fn reopen_subagent(sub: &mut TrackedSubagent, out: &mut Vec<HarnessEvent>) {
    sub.state = SubagentState::Running;
    sub.report_sent = None;
    sub.parent_received_report = None;
    sub.last_assistant_text = None;
    out.push(HarnessEvent::ItemReopened {
        native_id: sub.tool_call_id.clone(),
    });
}

/// Antigravity's `transcript.jsonl` encodes each value inside `tool_calls[].args`
/// as a JSON string (e.g. `"\"hello\""`, `"5000"`). Decode them back to JSON values.
pub(crate) fn decode_transcript_args(raw: Option<&Value>) -> Map<String, Value> {
    let mut out = Map::new();
    let Some(map) = raw.and_then(Value::as_object) else {
        return out;
    };
    for (k, v) in map {
        let decoded = match v.as_str() {
            Some(s) => serde_json::from_str::<Value>(s).unwrap_or_else(|_| v.clone()),
            None => v.clone(),
        };
        out.insert(k.clone(), decoded);
    }
    out
}

/// Extract `(conversationId, logAbsoluteUri)` from an `invoke_subagent` result block.
fn parse_created_subagent(content: &str) -> Option<(String, Option<String>)> {
    let rest = content.split_once(CREATED_SUBAGENT_MARKER)?.1;
    let brace = rest.find('{')?;
    let json_slice = &rest[brace..];
    let val = serde_json::Deserializer::from_str(json_slice)
        .into_iter::<Value>()
        .next()?
        .ok()?;
    let conv_id = val
        .get("conversationId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?
        .to_owned();
    let log_uri = val
        .get("logAbsoluteUri")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    Some((conv_id, log_uri))
}

/// Parse `[Message] timestamp=... sender=<id> priority=... content=<msg>` from a
/// `SYSTEM_MESSAGE` entry in the parent transcript.
fn parse_system_message(content: &str) -> Option<(String, String)> {
    let body = content.split_once("[Message] ")?.1;
    let sender_rest = body.split_once("sender=")?.1;
    let sender = sender_rest.split_whitespace().next()?.to_owned();
    let msg_raw = sender_rest.split_once("content=")?.1;
    let msg = msg_raw
        .strip_suffix("</SYSTEM_MESSAGE>")
        .unwrap_or(msg_raw)
        .trim()
        .to_owned();
    if sender.is_empty() || msg.is_empty() {
        return None;
    }
    Some((sender, msg))
}

/// Decode a `file://` URI into a local filesystem path.
fn decode_file_uri(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let path_part = rest.strip_prefix("localhost").unwrap_or(rest);
    if path_part.is_empty() {
        return None;
    }
    let bytes = percent_decode(path_part.as_bytes());
    let decoded = String::from_utf8_lossy(&bytes);
    #[cfg(windows)]
    let normalized = {
        let s = decoded.as_ref();
        let b = s.as_bytes();
        if b.len() >= 3 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b':' {
            &s[1..]
        } else {
            s
        }
    };
    #[cfg(not(windows))]
    let normalized = decoded.as_ref();
    Some(PathBuf::from(normalized))
}

fn percent_decode(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        if input[i] == b'%'
            && i + 2 < input.len()
            && let (Some(hi), Some(lo)) = (hex_val(input[i + 1]), hex_val(input[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(input[i]);
        i += 1;
    }
    out
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Strip `Created At: ...` / `Completed At: ...` metadata lines that `agy`
/// prepends to every `GENERIC` tool output in `transcript.jsonl`.
fn clean_generic_content(content: Option<&str>, error: Option<&str>) -> String {
    let text = content.unwrap_or_default();
    let mut lines = text.lines().peekable();
    while let Some(&line) = lines.peek() {
        if line.starts_with("Created At:") || line.starts_with("Completed At:") {
            lines.next();
        } else {
            break;
        }
    }
    let cleaned = lines.collect::<Vec<_>>().join("\n");
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        error.unwrap_or_default().trim().to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn cap_output(s: &str) -> String {
    if s.len() <= MAX_TOOL_OUTPUT_BYTES {
        return s.to_owned();
    }
    let mut end = MAX_TOOL_OUTPUT_BYTES;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = s[..end].to_owned();
    out.push_str("\n… (truncated)");
    out
}

fn str_in_map(map: &Map<String, Value>, keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|k| map.get(*k).and_then(Value::as_str))
        .map(str::to_owned)
}

fn transcript_tool_body(name: &str, args: &Map<String, Value>, cwd: &str) -> ItemBody {
    let mut input = args.clone();
    let (tool_name, tool_kind) = match name {
        "run_command" => ("Shell".to_owned(), ToolKind::Command),
        "read_file" | "view_file" | "view_file_outline" | "view_code_item" => {
            ("Read".to_owned(), ToolKind::FileRead)
        }
        "write_file" | "write_to_file" => ("Write".to_owned(), ToolKind::FileChange),
        "edit_file" | "replace_file_content" | "multi_replace_file_content" => {
            ("Edit".to_owned(), ToolKind::FileChange)
        }
        "grep_search" | "find_by_name" | "list_dir" | "search_web" => {
            (pretty_tool_name(name), ToolKind::Search)
        }
        "read_url_content" | "fetch_url" => ("WebFetch".to_owned(), ToolKind::WebFetch),
        "generate_image" => ("Generate image".to_owned(), ToolKind::Other),
        "invoke_subagent" => ("Subagent".to_owned(), ToolKind::Other),
        _ => (pretty_tool_name(name), ToolKind::Other),
    };
    match tool_kind {
        ToolKind::Command => {
            if let Some(cmd) = str_in_map(args, &["CommandLine", "command", "cmd"]) {
                input.insert("command".into(), json!(cmd));
            }
        }
        ToolKind::FileRead | ToolKind::FileChange => {
            if let Some(path) = str_in_map(
                args,
                &["Path", "TargetFile", "AbsolutePath", "file_path", "path"],
            ) {
                input.insert("file_path".into(), json!(path));
            }
        }
        _ => {}
    }
    let raw_title = match tool_kind {
        ToolKind::Command => str_in_map(args, &["CommandLine", "command", "toolSummary"]),
        ToolKind::FileRead | ToolKind::FileChange => input
            .get("file_path")
            .and_then(Value::as_str)
            .map(|p| relative_path(p, cwd)),
        ToolKind::Search => str_in_map(
            args,
            &[
                "Query",
                "query",
                "Pattern",
                "pattern",
                "DirectoryPath",
                "SearchPath",
                "SearchDirectory",
            ],
        ),
        ToolKind::WebFetch => str_in_map(args, &["Url", "url"]),
        _ => str_in_map(
            args,
            &[
                "ImageName",
                "Role",
                "role",
                "toolSummary",
                "Prompt",
                "prompt",
                "Message",
                "Path",
                "Url",
            ],
        ),
    }
    .unwrap_or_else(|| tool_name.clone());
    ItemBody::ToolCall {
        tool: tool_name,
        tool_kind,
        title: one_line(&raw_title, 200),
        input: Value::Object(input),
        output: None,
        is_error: false,
        images: Vec::new(),
    }
}

fn pretty_tool_name(name: &str) -> String {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => "Tool".to_owned(),
    }
}

fn relative_path(path: &str, cwd: &str) -> String {
    let prefix = cwd.trim_end_matches(['/', '\\']);
    if !prefix.is_empty()
        && let Some(rest) = path.strip_prefix(prefix)
        && let Some(rel) = rest.strip_prefix(['/', '\\'])
    {
        return rel.to_owned();
    }
    path.to_owned()
}

fn one_line(text: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut count = 0;
    let mut space = false;
    for c in text.chars() {
        if c.is_whitespace() {
            if !out.is_empty() {
                space = true;
            }
            continue;
        }
        if count + usize::from(space) >= max_chars {
            out.push('…');
            break;
        }
        if space {
            out.push(' ');
            count += 1;
            space = false;
        }
        out.push(c);
        count += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    fn append_line(path: &Path, value: &Value) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        writeln!(f, "{}", serde_json::to_string(value).unwrap()).unwrap();
    }

    fn temp_brain(tag: &str) -> PathBuf {
        loft_config::private_temp_dir(&format!("agentloft-subagents-{tag}-{}", std::process::id()))
            .unwrap()
    }

    #[test]
    fn streams_child_steps_and_report_and_handles_reopen() {
        let brain = temp_brain("stream");
        let parent_id = "parent-1";
        let child_id = "child-1";
        let parent_log = brain
            .join(parent_id)
            .join(".system_generated/logs/transcript_full.jsonl");
        let child_log = brain
            .join(child_id)
            .join(".system_generated/logs/transcript_full.jsonl");

        let mut watcher = SubagentWatcher::new(brain.clone(), "/repo".into());
        watcher.on_notice(SubagentNotice::SessionReady {
            session_id: parent_id.into(),
            resumed: false,
        });
        watcher.on_notice(SubagentNotice::Launched {
            tool_call_id: "call_sub1".into(),
            role: "Icon Artist".into(),
            prompt: "Draw an icon".into(),
        });
        assert!(watcher.needs_poll());

        // Parent writes planner response + subagent launch receipt.
        append_line(
            &parent_log,
            &json!({
                "step_index": 1,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "tool_calls": [{
                    "name": "invoke_subagent",
                    "args": {
                        "Role": "\"Icon Artist\"",
                        "Prompt": "\"Draw an icon\"",
                        "TypeName": "\"image-generator\""
                    }
                }]
            }),
        );
        let child_uri = {
            let p = child_log.to_string_lossy().replace('\\', "/");
            if p.starts_with('/') {
                format!("file://{p}")
            } else {
                format!("file:///{p}")
            }
        };
        let created_json = serde_json::to_string_pretty(&json!({
            "conversationId": child_id,
            "logAbsoluteUri": child_uri,
        }))
        .unwrap();
        append_line(
            &parent_log,
            &json!({
                "step_index": 2,
                "type": "GENERIC",
                "status": "DONE",
                "content": format!(
                    "Created At: 2026-12-07T14:00:00Z\nCompleted At: 2026-12-07T14:00:01Z\nCreated the following subagent:\n{created_json}\nThe subagent will send you a message.",
                )
            }),
        );

        // Child receives prompt and begins a tool call.
        append_line(
            &child_log,
            &json!({
                "step_index": 0,
                "type": "SYSTEM_MESSAGE",
                "status": "DONE",
                "content": "[Message] sender=parent-1 content=Draw an icon"
            }),
        );
        append_line(
            &child_log,
            &json!({
                "step_index": 1,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "thinking": "Sketching options",
                "tool_calls": [{
                    "name": "run_command",
                    "args": {
                        "CommandLine": "\"echo hi\"",
                        "toolSummary": "\"Say hi\""
                    }
                }]
            }),
        );

        let evs = watcher.poll();
        // Reasoning + Shell tool started under parent `call_sub1`.
        assert!(evs.iter().any(|e| matches!(
            e,
            HarnessEvent::ItemStarted {
                parent: Some(p),
                body: ItemBody::Reasoning { text },
                ..
            } if p == "call_sub1" && text == "Sketching options"
        )));
        assert!(evs.iter().any(|e| matches!(
            e,
            HarnessEvent::ItemStarted {
                parent: Some(p),
                body: ItemBody::ToolCall { tool, tool_kind: ToolKind::Command, title, .. },
                ..
            } if p == "call_sub1" && tool == "Shell" && title == "echo hi"
        )));
        assert!(watcher.needs_poll(), "subagent is still running");

        // Child finishes command, sends report to parent, and ends its turn.
        append_line(
            &child_log,
            &json!({
                "step_index": 2,
                "type": "GENERIC",
                "status": "DONE",
                "content": "Created At: t1\nCompleted At: t2\nCommand output:\nhi"
            }),
        );
        append_line(
            &child_log,
            &json!({
                "step_index": 3,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "tool_calls": [{
                    "name": "send_message",
                    "args": {
                        "Recipient": "\"parent-1\"",
                        "Message": "\"Saved icon to /repo/icon.png\""
                    }
                }]
            }),
        );
        append_line(
            &child_log,
            &json!({
                "step_index": 4,
                "type": "GENERIC",
                "status": "DONE",
                "content": "Created At: t3\nCompleted At: t4\nMessage sent to \"parent-1\"."
            }),
        );
        append_line(
            &child_log,
            &json!({
                "step_index": 5,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "content": "Sent report via send_message."
            }),
        );

        let evs2 = watcher.poll();
        assert!(evs2.iter().any(|e| matches!(
            e,
            HarnessEvent::ItemCompleted {
                native_id,
                tool_result: Some(ToolResult { output, is_error: false, .. }),
                status: ItemStatus::Completed,
                ..
            } if native_id == "call_sub1:s1:t0" && output == "Command output:\nhi"
        )));
        // Subagent itself completes with the `send_message` report, not the brief closing line.
        assert!(evs2.iter().any(|e| matches!(
            e,
            HarnessEvent::ItemCompleted {
                native_id,
                tool_result: Some(ToolResult { output, is_error: false, .. }),
                status: ItemStatus::Completed,
                ..
            } if native_id == "call_sub1" && output == "Saved icon to /repo/icon.png"
        )));
        assert!(
            !watcher.needs_poll(),
            "subagent finished and no turn active"
        );

        // Later cleanup `manage_subagents(kill_all)` does NOT overwrite Completed -> Declined.
        let kill_evs = watcher.on_notice(SubagentNotice::Killed {
            conversation_ids: None,
        });
        assert!(kill_evs.is_empty());

        // A follow-up message reopens the subagent, runs a step, and completes again.
        append_line(
            &child_log,
            &json!({
                "step_index": 6,
                "type": "SYSTEM_MESSAGE",
                "status": "DONE",
                "content": "[Message] sender=parent-1 content=Make it brighter"
            }),
        );
        append_line(
            &child_log,
            &json!({
                "step_index": 7,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "content": "Made it brighter."
            }),
        );
        let evs3 = watcher.poll();
        assert!(evs3.iter().any(|e| matches!(
            e,
            HarnessEvent::ItemReopened { native_id } if native_id == "call_sub1"
        )));
        assert!(evs3.iter().any(|e| matches!(
            e,
            HarnessEvent::ItemCompleted {
                native_id,
                tool_result: Some(ToolResult { output, is_error: false, .. }),
                status: ItemStatus::Completed,
                ..
            } if native_id == "call_sub1" && output == "Made it brighter."
        )));

        let _ = std::fs::remove_dir_all(brain);
    }

    #[test]
    fn parallel_mixed_tool_calls_match_by_role_and_kill_marks_running_declined() {
        let brain = temp_brain("parallel");
        let parent_id = "p-par";
        let parent_log = brain
            .join(parent_id)
            .join(".system_generated/logs/transcript.jsonl");

        let mut watcher = SubagentWatcher::new(brain.clone(), "/repo".into());
        watcher.on_notice(SubagentNotice::SessionReady {
            session_id: parent_id.into(),
            resumed: false,
        });
        watcher.on_notice(SubagentNotice::Launched {
            tool_call_id: "call_a".into(),
            role: "Dragon".into(),
            prompt: "p1".into(),
        });
        watcher.on_notice(SubagentNotice::Launched {
            tool_call_id: "call_b".into(),
            role: "Knight".into(),
            prompt: "p2".into(),
        });

        append_line(
            &parent_log,
            &json!({
                "step_index": 1,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "tool_calls": [
                    {"name": "run_command", "args": {"CommandLine": "\"ls\""}},
                    {"name": "invoke_subagent", "args": {"Role": "\"Knight\"", "Prompt": "\"p2\""}},
                    {"name": "invoke_subagent", "args": {"Role": "\"Dragon\"", "Prompt": "\"p1\""}}
                ]
            }),
        );
        append_line(
            &parent_log,
            &json!({"step_index": 2, "type": "GENERIC", "status": "DONE", "content": "ok"}),
        );
        append_line(
            &parent_log,
            &json!({
                "step_index": 3,
                "type": "GENERIC",
                "status": "DONE",
                "content": "Created the following subagent:\n{\"conversationId\": \"conv-knight\"}"
            }),
        );
        append_line(
            &parent_log,
            &json!({
                "step_index": 4,
                "type": "GENERIC",
                "status": "DONE",
                "content": "Created the following subagent:\n{\"conversationId\": \"conv-dragon\"}"
            }),
        );

        let _ = watcher.poll();
        assert_eq!(watcher.subagents["conv-knight"].tool_call_id, "call_b");
        assert_eq!(watcher.subagents["conv-dragon"].tool_call_id, "call_a");

        // Kill only Knight; Dragon remains running.
        let evs = watcher.on_notice(SubagentNotice::Killed {
            conversation_ids: Some(vec!["conv-knight".into()]),
        });
        assert!(evs.iter().any(|e| matches!(
            e,
            HarnessEvent::ItemCompleted {
                native_id,
                status: ItemStatus::Declined,
                ..
            } if native_id == "call_b"
        )));
        assert!(watcher.needs_poll(), "Dragon is still running");

        let _ = std::fs::remove_dir_all(brain);
    }

    #[test]
    fn turn_ended_closes_unmatched_launches_when_no_transcript_exists() {
        let brain = temp_brain("missing");
        let mut watcher = SubagentWatcher::new(brain.clone(), "/repo".into());
        watcher.on_notice(SubagentNotice::SessionReady {
            session_id: "never-written".into(),
            resumed: false,
        });
        watcher.on_notice(SubagentNotice::Launched {
            tool_call_id: "call_1".into(),
            role: "Helper".into(),
            prompt: "hi".into(),
        });
        let evs = watcher.on_notice(SubagentNotice::TurnEnded {
            waits_for_subagents: true,
        });
        assert!(evs.iter().any(|e| matches!(
            e,
            HarnessEvent::ItemCompleted {
                native_id,
                status: ItemStatus::Completed,
                ..
            } if native_id == "call_1"
        )));
        assert!(!watcher.needs_poll());
        let _ = std::fs::remove_dir_all(brain);
    }

    #[test]
    fn resumed_session_ignores_historical_subagents() {
        let brain = temp_brain("resume");
        let parent_id = "p-res";
        let parent_log = brain
            .join(parent_id)
            .join(".system_generated/logs/transcript.jsonl");
        append_line(
            &parent_log,
            &json!({
                "step_index": 1,
                "type": "GENERIC",
                "status": "DONE",
                "content": "Created the following subagent:\n{\"conversationId\": \"old-child\"}"
            }),
        );

        let mut watcher = SubagentWatcher::new(brain.clone(), "/repo".into());
        watcher.on_notice(SubagentNotice::SessionReady {
            session_id: parent_id.into(),
            resumed: true,
        });
        watcher.on_notice(SubagentNotice::Launched {
            tool_call_id: "call_new".into(),
            role: "Fresh".into(),
            prompt: "new".into(),
        });
        let _ = watcher.poll();
        assert!(!watcher.subagents.contains_key("old-child"));
        assert_eq!(watcher.unmatched_launches.len(), 1);
        let _ = std::fs::remove_dir_all(brain);
    }

    #[test]
    fn partial_lines_and_child_tool_errors_are_handled_cleanly() {
        let brain = temp_brain("partial");
        let parent_id = "p-part";
        let child_id = "c-part";
        let parent_log = brain
            .join(parent_id)
            .join(".system_generated/logs/transcript_full.jsonl");
        let child_log = brain
            .join(child_id)
            .join(".system_generated/logs/transcript_full.jsonl");

        let mut watcher = SubagentWatcher::new(brain.clone(), "/repo".into());
        watcher.on_notice(SubagentNotice::SessionReady {
            session_id: parent_id.into(),
            resumed: false,
        });
        watcher.on_notice(SubagentNotice::Launched {
            tool_call_id: "call_err".into(),
            role: "Artist".into(),
            prompt: "draw".into(),
        });
        append_line(
            &parent_log,
            &json!({
                "step_index": 1,
                "type": "GENERIC",
                "status": "DONE",
                "content": format!(
                    "Created the following subagent:\n{{\"conversationId\":\"{child_id}\"}}"
                )
            }),
        );
        let _ = watcher.poll();

        // Write a partial JSON line without trailing newline: poll must ignore it until finished.
        std::fs::create_dir_all(child_log.parent().unwrap()).unwrap();
        let line1 = serde_json::to_string(&json!({
            "step_index": 1,
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "tool_calls": [{
                "name": "generate_image",
                "args": {"ImageName": "\"crest\""}
            }]
        }))
        .unwrap();
        let split = line1.len() / 2;
        std::fs::write(&child_log, &line1[..split]).unwrap();
        assert!(watcher.poll().is_empty());

        // Complete the line + append an ERROR tool result + final report.
        {
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(&child_log)
                .unwrap();
            writeln!(f, "{}", &line1[split..]).unwrap();
        }
        append_line(
            &child_log,
            &json!({
                "step_index": 2,
                "type": "GENERIC",
                "status": "ERROR",
                "error": "HTTP 503 capacity error",
                "content": "Created At: t1\nCompleted At: t2\nEncountered error: HTTP 503"
            }),
        );
        append_line(
            &child_log,
            &json!({
                "step_index": 3,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "content": "Could not render crest."
            }),
        );

        let evs = watcher.poll();
        assert!(evs.iter().any(|e| matches!(
            e,
            HarnessEvent::ItemStarted {
                native_id,
                parent: Some(p),
                body: ItemBody::ToolCall { tool, title, .. },
            } if native_id == "call_err:s1:t0" && p == "call_err" && tool == "Generate image" && title == "crest"
        )));
        assert!(evs.iter().any(|e| matches!(
            e,
            HarnessEvent::ItemCompleted {
                native_id,
                tool_result: Some(ToolResult { output, is_error: true, .. }),
                status: ItemStatus::Failed,
                ..
            } if native_id == "call_err:s1:t0" && output.contains("HTTP 503")
        )));
        assert!(evs.iter().any(|e| matches!(
            e,
            HarnessEvent::ItemCompleted {
                native_id,
                tool_result: Some(ToolResult { output, is_error: false, .. }),
                status: ItemStatus::Completed,
                ..
            } if native_id == "call_err" && output == "Could not render crest."
        )));

        assert_eq!(
            decode_file_uri("file:///tmp/my%20folder/transcript.jsonl"),
            Some(PathBuf::from("/tmp/my folder/transcript.jsonl"))
        );

        let _ = std::fs::remove_dir_all(brain);
    }
}

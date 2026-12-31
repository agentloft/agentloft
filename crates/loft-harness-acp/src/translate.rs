//! Pure translation between ACP (Agent Client Protocol v1, JSON-RPC 2.0 over
//! newline-delimited stdio) and canonical harness events. No I/O, so recorded
//! sessions in `fixtures/` replay in tests.
//!
//! Field names follow the stable v1 schema (`agent-client-protocol-schema`
//! 1.15) and were checked against OpenCode 2.2.5's real output. Parsing is
//! tolerant: unknown updates, fields and content blocks are ignored.

use crate::subagents::SubagentNotice;
use loft_harness::{HarnessEvent, McpServer, ToolResult};
use loft_protocol::{
    ContextUse, DecisionKind, DeltaChannel, ItemBody, ItemStatus, NoticeLevel, PermissionMode,
    Question, QuestionOption, RequestKind, RequestReply, ToolKind, TurnStatus, Usage,
};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

/// ACP protocol version we speak.
pub const PROTOCOL_VERSION: u64 = 1;

#[derive(Debug, Clone)]
pub enum Out {
    Event(HarnessEvent),
    Send(Value),
    /// Reply to a pending `SessionCommand::Query` (e.g. Kiro `/context`).
    QueryReply(Result<Value, String>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pending {
    Initialize,
    NewSession,
    LoadSession,
    ResumeSession,
    Prompt,
    /// Kiro's `_kiro/session/compact` extension RPC.
    Compact,
    /// Kiro's `_kiro/session/context` extension RPC.
    ContextQuery,
    /// Kiro's `_session/steer` extension RPC.
    Steer,
    /// OpenCode's `_session/steering` extension RPC (its message is kept in
    /// `Translator::steers` until it is answered).
    Steering,
    /// A model switch can replace the advertised effort options.
    SetModel,
    Setting,
}

/// A select-style session setting (model or mode) the agent advertised.
#[derive(Debug, Clone, PartialEq)]
enum Setting {
    /// `configOptions[]` entry → `session/set_config_option {configId, value}`.
    ConfigOption {
        id: String,
        current: String,
        values: Vec<String>,
    },
    /// Legacy `modes` → `session/set_mode {modeId}`.
    LegacyMode {
        current: String,
        values: Vec<String>,
    },
    /// Legacy (unstable) `models` → `session/set_model {modelId}`.
    LegacyModel {
        current: String,
        values: Vec<String>,
    },
}

impl Setting {
    fn current(&self) -> &str {
        match self {
            Setting::ConfigOption { current, .. }
            | Setting::LegacyMode { current, .. }
            | Setting::LegacyModel { current, .. } => current,
        }
    }

    fn values(&self) -> &[String] {
        match self {
            Setting::ConfigOption { values, .. }
            | Setting::LegacyMode { values, .. }
            | Setting::LegacyModel { values, .. } => values,
        }
    }

    fn set_current(&mut self, value: &str) {
        match self {
            Setting::ConfigOption { current, .. }
            | Setting::LegacyMode { current, .. }
            | Setting::LegacyModel { current, .. } => *current = value.to_owned(),
        }
    }
}

/// One `tool_call`, merged with every `tool_call_update` seen so far.
#[derive(Debug, Clone, Default)]
struct ToolState {
    /// `ItemStarted` was emitted.
    started: bool,
    /// `ItemCompleted` was emitted.
    done: bool,
    name: Option<String>,
    title: String,
    kind: Option<String>,
    status: Option<String>,
    /// MCP server name from Kiro's `_meta.kiro.serverName` on `tool_call` /
    /// `tool_call_update`. Used for display/normalization when Kiro skips
    /// `session/request_permission` (e.g. Full Access), never to auto-approve
    /// a permission request (which requires `_meta.kiro.mcpTool`).
    kiro_server: Option<String>,
    raw_input: Value,
    raw_output: Value,
    content: Vec<Value>,
    locations: Vec<Value>,
    /// Output already streamed as `ItemDelta`s.
    streamed: String,
}

impl ToolState {
    /// Apply a `ToolCall` / `ToolCallUpdate` object: present fields replace.
    fn merge(&mut self, u: &Value) {
        let s = |k: &str| u.get(k).and_then(Value::as_str).map(str::to_owned);
        if let Some(v) = s("name") {
            self.name = Some(v);
        }
        if let Some(v) = s("title").filter(|t| !t.is_empty()) {
            self.title = v;
        }
        if let Some(v) = s("kind") {
            self.kind = Some(v);
        }
        if let Some(v) = s("status") {
            self.status = Some(v);
        }
        if let Some(v) = u
            .pointer("/_meta/kiro/serverName")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            self.kiro_server = Some(v.to_owned());
        }
        if let Some(v) = u.get("rawInput").filter(|v| !is_empty(v)) {
            self.raw_input = v.clone();
        }
        if let Some(v) = u.get("rawOutput").filter(|v| !v.is_null()) {
            self.raw_output = v.clone();
        }
        if let Some(v) = u.get("content").and_then(Value::as_array) {
            self.content = v.clone();
        }
        if let Some(v) = u.get("locations").and_then(Value::as_array) {
            self.locations = v.clone();
        }
    }

    fn is_finished(&self) -> bool {
        matches!(self.status.as_deref(), Some("completed" | "failed"))
    }

    /// Still waiting for input or approval; not worth showing yet.
    fn is_pending(&self) -> bool {
        matches!(self.status.as_deref(), None | Some("pending"))
    }
}

#[derive(Debug, Clone)]
struct OpenRequest {
    /// The agent's JSON-RPC id, echoed back verbatim.
    rpc_id: Value,
    kind: OpenRequestKind,
}

#[derive(Debug, Clone)]
enum OpenRequestKind {
    /// `session/request_permission`: `(kind, optionId)` pairs, in the agent's order.
    Permission { options: Vec<(String, String)> },
    /// `elicitation/create` (`mode: "form"`): fields to encode back into `content`.
    Elicitation { fields: Vec<ElicitationField> },
}

#[derive(Debug, Clone)]
struct ElicitationField {
    /// Property name in `requestedSchema.properties` (also `Question::id`).
    key: String,
    kind: ElicitationFieldKind,
}

#[derive(Debug, Clone)]
enum ElicitationFieldKind {
    SingleSelect {
        /// `(display_label, const_value)` in option order.
        options: Vec<(String, String)>,
        /// Companion `<key>_other` property name, if paired.
        other_key: Option<String>,
    },
    MultiSelect {
        /// `(display_label, const_value)` in option order.
        options: Vec<(String, String)>,
        /// Companion `<key>_other` property name, if paired.
        other_key: Option<String>,
    },
    Boolean,
    String,
    Integer,
    Number,
}

/// A message's text and its images as `(mime, base64)`.
type Message = (String, Vec<(String, String)>);

/// The streamed message or thought currently open.
#[derive(Debug, Clone)]
struct OpenStream {
    native_id: String,
    channel: DeltaChannel,
    message_id: Option<String>,
}

#[derive(Debug, Default)]
pub struct Translator {
    /// Human name for messages ("OpenCode").
    pub agent: String,
    next_id: u64,
    pending: HashMap<u64, Pending>,
    pub cwd: String,
    pub model: Option<String>,
    pub mode: Option<PermissionMode>,
    /// Reasoning effort wanted (a `thought_level` value); `None` = the
    /// agent's default.
    pub effort: Option<String>,
    resume: Option<String>,
    mcp_servers: Vec<McpServer>,
    /// MCP servers whose tool calls are approved automatically.
    pub auto_allow_mcp: Vec<String>,

    // -- agent capabilities (from `initialize`) --
    load_session: bool,
    resume_session: bool,
    pub(crate) is_antigravity: bool,
    pub(crate) is_kiro: bool,
    pub(crate) is_opencode: bool,
    /// OpenCode takes messages mid-turn (`_meta.steering.supported`); older
    /// versions don't, and refuse a second prompt while one is running.
    takes_steering: bool,
    agent_version: Option<String>,
    pub(crate) auth_hint: Option<String>,
    /// The session could not be opened; every turn fails with this.
    fatal: Option<String>,

    // -- session --
    session_id: Option<String>,
    /// `session/load` in flight: its history replay is not re-emitted.
    replaying: bool,
    model_setting: Option<Setting>,
    pub(crate) awaiting_models: bool,
    mode_setting: Option<Setting>,
    /// The `thought_level` option (OpenCode's `effort`). Its values depend
    /// on the model, and switching models resets it.
    effort_setting: Option<Setting>,
    /// Kiro accepts concrete effort levels, including the model's default.
    default_effort: Option<String>,
    /// Setting changes in flight; prompts wait for them.
    settings_in_flight: usize,
    /// Prompts queued until the session exists, with `(mime, base64)` images.
    queued: VecDeque<(String, Vec<(String, String)>)>,
    /// The agent accepts image content blocks (`promptCapabilities.image`).
    images_ok: bool,
    /// Latest Kiro `/context` breakdown translated from `session_info_update`.
    last_kiro_context: Option<Value>,
    /// A `/context` query is waiting for a reply.
    want_context: bool,
    /// A fresh `session_info_update` answered the in-flight `_kiro/session/context`.
    saw_fresh_context: bool,

    // -- turn --
    /// The latest prompt owns completion. Antigravity ends superseded RPCs
    /// as it takes steering messages, before the final assistant reply.
    active_prompt: Option<u64>,
    /// OpenCode: messages sent into the turn and not answered yet, by
    /// request id (so in the order they were sent).
    steers: BTreeMap<u64, Message>,
    /// OpenCode: messages it couldn't take mid-turn. They go in once it is
    /// seen working, or as the turn's next prompt when this one ends.
    held: Vec<Message>,
    /// OpenCode: how the prompt ended while `steers` were still unanswered.
    /// One of them may turn out to need a prompt of its own.
    ended: Option<(TurnStatus, Option<String>)>,
    turn_usage: Option<Usage>,
    interrupted: bool,
    /// Cumulative session cost when the turn started (`usage_update.cost`).
    cost_at_start: Option<f64>,
    cost_now: Option<f64>,
    stream: Option<OpenStream>,
    seq: u64,
    tools: HashMap<String, ToolState>,
    /// Tool call ids in arrival order, for flushing at turn end.
    tool_order: Vec<String>,
    approvals: HashMap<String, OpenRequest>,

    // -- Antigravity background work & autonomous wakeups --
    /// Non-daemon tool calls still `in_progress` after `end_turn`.
    background_tools: HashMap<String, ToolState>,
    /// Arrival order of `background_tools`.
    background_order: Vec<String>,
    /// Daemon/cancelled tool ids already closed whose late update is ignored.
    retired_tools: HashSet<String>,
    /// Subagents launched in the current turn (`agy < 1.5.16` returns
    /// `end_turn` before they reply).
    launched_subagents: Vec<String>,
    /// Subagents still running after `end_turn` (`agy < 1.5.16`).
    waiting_subagents: Vec<String>,
    /// LLM steps completed since the last `invoke_subagent` call in this turn.
    steps_since_subagent: usize,
    /// Last `BackgroundTasks` list emitted, to avoid redundant updates.
    last_waiting: Vec<String>,
    /// Unsolicited turn started by Antigravity with no `session/prompt` open.
    autonomous_turn: bool,
    /// An assistant reply chunk arrived since the last tool/thought in the
    /// autonomous turn.
    autonomous_spoke: bool,
    /// Ready to finish the autonomous turn after a short quiet window.
    autonomous_settle: bool,
    /// Pending signals for the local Antigravity subagent transcript watcher.
    subagent_notices: Vec<SubagentNotice>,
}

impl Translator {
    pub fn new(
        agent: impl Into<String>,
        cwd: String,
        model: Option<String>,
        mode: Option<PermissionMode>,
        resume: Option<String>,
        mcp_servers: Vec<McpServer>,
    ) -> Self {
        Self {
            agent: agent.into(),
            cwd,
            model,
            mode,
            resume,
            mcp_servers,
            ..Self::default()
        }
    }

    fn request(&mut self, kind: Pending, method: &str, params: Value) -> Value {
        self.next_id += 1;
        self.pending.insert(self.next_id, kind);
        json!({ "jsonrpc": "2.0", "id": self.next_id, "method": method, "params": params })
    }

    fn notify(method: &str, params: Value) -> Value {
        json!({ "jsonrpc": "2.0", "method": method, "params": params })
    }

    fn reply(id: Value, result: Value) -> Value {
        json!({ "jsonrpc": "2.0", "id": id, "result": result })
    }

    fn notice(level: NoticeLevel, text: impl Into<String>) -> Out {
        Out::Event(HarnessEvent::Notice {
            level,
            text: text.into(),
        })
    }

    // -- outgoing -----------------------------------------------------------

    pub fn initialize(&mut self) -> Value {
        self.request(Pending::Initialize, "initialize", initialize_params())
    }

    fn mcp_servers_json(&self) -> Value {
        Value::Array(
            self.mcp_servers
                .iter()
                .map(|s| json!({ "name": s.name, "command": s.command, "args": s.args, "env": [] }))
                .collect(),
        )
    }

    fn open_session(&mut self) -> Vec<Out> {
        let mut params = json!({ "cwd": self.cwd, "mcpServers": self.mcp_servers_json() });
        if self.is_kiro && self.mode == Some(PermissionMode::FullAccess) {
            params["_meta"] = json!({ "kiro": { "policyPreset": ["allow-all"] } });
        }
        match self.resume.clone() {
            Some(id) if self.load_session => {
                self.replaying = true;
                params["sessionId"] = json!(id);
                vec![Out::Send(self.request(
                    Pending::LoadSession,
                    "session/load",
                    params,
                ))]
            }
            Some(id) if self.resume_session => {
                params["sessionId"] = json!(id);
                vec![Out::Send(self.request(
                    Pending::ResumeSession,
                    "session/resume",
                    params,
                ))]
            }
            Some(_) => {
                self.resume = None;
                vec![
                    Self::notice(
                        NoticeLevel::Warning,
                        format!(
                            "{} can't resume sessions over ACP; started a new one.",
                            self.agent
                        ),
                    ),
                    Out::Send(self.request(Pending::NewSession, "session/new", params)),
                ]
            }
            None => vec![Out::Send(self.request(
                Pending::NewSession,
                "session/new",
                params,
            ))],
        }
    }

    fn send_prompt(
        &mut self,
        text: &str,
        images: Vec<(String, String)>,
        session: &str,
    ) -> Vec<Out> {
        if self.is_kiro && images.is_empty() && text.trim() == "/compact" {
            let request = self.request(
                Pending::Compact,
                "_kiro/session/compact",
                json!({ "sessionId": session }),
            );
            self.active_prompt = Some(self.next_id);
            return vec![Out::Send(request)];
        }
        let mut out = Vec::new();
        let prompt = self.prompt_blocks(text, &images, &mut out);
        if self.active_prompt.is_none() {
            self.cost_at_start = self.cost_now;
        }
        let request = self.request(
            Pending::Prompt,
            "session/prompt",
            json!({ "sessionId": session, "prompt": prompt }),
        );
        self.active_prompt = Some(self.next_id);
        out.push(Out::Send(request));
        out
    }

    /// A message as ACP content blocks; `out` gets a notice if the agent
    /// takes no images.
    fn prompt_blocks(
        &self,
        text: &str,
        images: &[(String, String)],
        out: &mut Vec<Out>,
    ) -> Vec<Value> {
        let mut prompt = vec![json!({ "type": "text", "text": text })];
        if self.images_ok {
            prompt.extend(
                images
                    .iter()
                    .map(|(mime, data)| json!({ "type": "image", "mimeType": mime, "data": data })),
            );
        } else if !images.is_empty() {
            out.push(Self::notice(
                NoticeLevel::Warning,
                "This agent doesn't accept images; they weren't sent.",
            ));
        }
        prompt
    }

    fn ready_for_prompts(&self) -> Option<String> {
        (self.settings_in_flight == 0 && !self.awaiting_models)
            .then(|| self.session_id.clone())
            .flatten()
    }

    fn flush_queue(&mut self) -> Vec<Out> {
        if self.active_prompt.is_some() {
            return vec![];
        }
        let Some(session) = self.ready_for_prompts() else {
            return vec![];
        };
        // One prompt at a time; the core never queues more than one.
        match self.queued.pop_front() {
            Some((text, images)) => self.send_prompt(&text, images, &session),
            None => vec![],
        }
    }

    pub(crate) fn finish_model_wait(&mut self) -> Vec<Out> {
        self.awaiting_models = false;
        self.session_ready(Vec::new())
    }

    fn session_ready(&mut self, models: Vec<loft_protocol::ModelInfo>) -> Vec<Out> {
        let mut out = vec![Out::Event(HarnessEvent::SessionReady {
            models,
            native_session_id: self.session_id.clone().unwrap_or_default(),
            model: self
                .model_setting
                .as_ref()
                .map(|s| s.current().to_owned())
                .filter(|m| !m.is_empty()),
            slash_commands: vec![],
        })];
        let model = self.apply_model(self.is_kiro);
        // A model switch resets effort. Reapply it when the switch is answered.
        let switching = model.iter().any(|o| matches!(o, Out::Send(_)));
        out.extend(model);
        out.extend(self.apply_mode(false));
        if !switching {
            out.extend(self.apply_effort(false));
        }
        if self.want_context {
            if let Some(info) = self.last_kiro_context.clone() {
                self.want_context = false;
                out.push(Out::QueryReply(Ok(info)));
            } else if let Some(session) = self.session_id.clone() {
                self.saw_fresh_context = false;
                out.push(Out::Send(self.request(
                    Pending::ContextQuery,
                    "_kiro/session/context",
                    json!({ "sessionId": session }),
                )));
            }
        }
        out.extend(self.flush_queue());
        out
    }

    /// Ask Kiro for its context breakdown (`_kiro/session/context`).
    pub fn query_context(&mut self) -> Vec<Out> {
        if let Some(err) = &self.fatal {
            return vec![Out::QueryReply(Err(err.clone()))];
        }
        self.want_context = true;
        if let Some(session) = self.session_id.clone() {
            self.saw_fresh_context = false;
            return vec![Out::Send(self.request(
                Pending::ContextQuery,
                "_kiro/session/context",
                json!({ "sessionId": session }),
            ))];
        }
        vec![]
    }

    pub fn start_turn(&mut self, text: &str) -> Vec<Out> {
        self.start_turn_with(text, Vec::new())
    }

    pub(crate) fn startup_failed(&self) -> bool {
        self.fatal.is_some()
    }

    pub(crate) fn needs_autonomous_settle(&self) -> bool {
        self.autonomous_turn
            && self.autonomous_settle
            && self.active_prompt.is_none()
            && self.approvals.is_empty()
    }

    pub(crate) fn finish_autonomous_turn(&mut self) -> Vec<Out> {
        if !self.needs_autonomous_settle() {
            return vec![];
        }
        self.end_turn(TurnStatus::Completed, None)
    }

    /// `agy` 1.5.14 returned `end_turn` before subagents finished; 1.5.16+
    /// keeps `session/prompt` open until they reply.
    fn antigravity_returns_early_on_subagent(&self) -> bool {
        self.is_antigravity
            && self
                .agent_version
                .as_deref()
                .and_then(parse_semver)
                .is_some_and(|v| v < (1, 5, 16))
    }

    fn background_tasks(&self) -> Vec<String> {
        let mut labels: Vec<String> = self
            .background_order
            .iter()
            .filter_map(|id| self.background_tools.get(id))
            .map(background_tool_label)
            .collect();
        labels.extend(self.waiting_subagents.iter().cloned());
        labels
    }

    fn sync_background_tasks(&mut self) -> Vec<Out> {
        if !self.is_antigravity {
            return vec![];
        }
        let now = self.background_tasks();
        if now == self.last_waiting {
            return vec![];
        }
        self.last_waiting = now.clone();
        vec![Out::Event(HarnessEvent::BackgroundTasks(now))]
    }

    fn begin_autonomous_turn(&mut self) -> Vec<Out> {
        self.autonomous_turn = true;
        self.autonomous_spoke = false;
        self.autonomous_settle = false;
        self.interrupted = false;
        self.cost_at_start = self.cost_now;
        self.waiting_subagents.clear();
        if self.is_antigravity {
            self.subagent_notices.push(SubagentNotice::TurnStarted);
        }
        let mut out = self.sync_background_tasks();
        out.push(Out::Event(HarnessEvent::TurnStarted));
        out
    }

    pub(crate) fn take_subagent_notices(&mut self) -> Vec<SubagentNotice> {
        std::mem::take(&mut self.subagent_notices)
    }

    /// A prompt with images as `(mime, base64)`.
    pub fn start_turn_with(&mut self, text: &str, images: Vec<(String, String)>) -> Vec<Out> {
        self.interrupted = false;
        self.autonomous_turn = false;
        self.autonomous_spoke = false;
        self.autonomous_settle = false;
        self.waiting_subagents.clear();
        if self.is_antigravity {
            self.subagent_notices.push(SubagentNotice::TurnStarted);
        }
        let mut out = self.sync_background_tasks();
        out.push(Out::Event(HarnessEvent::TurnStarted));
        if let Some(error) = self.fatal.clone() {
            out.push(Out::Event(HarnessEvent::TurnCompleted {
                status: TurnStatus::Failed,
                usage: None,
                error: Some(error),
            }));
            return out;
        }
        self.queued.push_back((text.to_owned(), images));
        out.extend(self.flush_queue());
        out
    }

    pub(crate) fn steer_with(&mut self, text: &str, images: Vec<(String, String)>) -> Vec<Out> {
        if (self.active_prompt.is_some() || self.autonomous_turn)
            && let Some(session) = self.session_id.clone()
        {
            if self.is_kiro {
                let mut out = Vec::new();
                if text.trim().is_empty() {
                    if !images.is_empty() {
                        out.push(Self::notice(
                            NoticeLevel::Warning,
                            "Kiro doesn't accept images mid-turn; send them when the turn ends.",
                        ));
                    }
                    return out;
                }
                if !images.is_empty() {
                    out.push(Self::notice(
                        NoticeLevel::Warning,
                        "Kiro doesn't accept images mid-turn; only the text was sent.",
                    ));
                }
                let request = self.request(
                    Pending::Steer,
                    "_session/steer",
                    json!({ "sessionId": session, "message": text }),
                );
                out.push(Out::Send(request));
                return out;
            }
            if self.is_opencode {
                if self.takes_steering {
                    return self.send_steering((text.to_owned(), images), &session);
                }
                self.held.push((text.to_owned(), images));
                return vec![Self::notice(
                    NoticeLevel::Info,
                    "This version of OpenCode can't take a message mid-turn; it gets this one when it's done with the last. Update OpenCode to steer it.",
                )];
            }
            self.autonomous_turn = false;
            self.autonomous_spoke = false;
            self.autonomous_settle = false;
            return self.send_prompt(text, images, &session);
        }
        // The first prompt may still be waiting for initialization or a setting.
        if let Some((prompt, attachments)) = self.queued.back_mut() {
            prompt.push_str("\n\n");
            prompt.push_str(text);
            attachments.extend(images);
            return vec![];
        }
        // The reply can arrive as the client sends the steering message.
        self.start_turn_with(text, images)
    }

    /// A message into OpenCode's running turn. The turn's `session/prompt`
    /// stays the one that ends it.
    fn send_steering(&mut self, message: Message, session: &str) -> Vec<Out> {
        let mut out = Vec::new();
        let prompt = self.prompt_blocks(&message.0, &message.1, &mut out);
        let request = self.request(
            Pending::Steering,
            "_session/steering",
            json!({ "sessionId": session, "prompt": prompt }),
        );
        self.steers.insert(self.next_id, message);
        out.push(Out::Send(request));
        out
    }

    /// OpenCode answers `injected`, or `promptRequired` when nothing is
    /// running: the turn just ended, or hasn't quite started.
    fn on_steering_reply(&mut self, id: u64, v: &Value) -> Vec<Out> {
        let Some(message) = self.steers.remove(&id) else {
            return vec![]; // the turn it was for is over
        };
        let mut out = Vec::new();
        if let Some(err) = v.get("error") {
            let msg = str_at(err, "message");
            // Not tried again this session: it would fail at every step.
            self.takes_steering = false;
            self.held.push(message);
            out.push(Self::notice(
                NoticeLevel::Warning,
                format!(
                    "{} couldn't steer the turn: {msg}. It gets the message when it's done with the last.",
                    self.agent
                ),
            ));
        } else if v.pointer("/result/outcome").and_then(Value::as_str) != Some("injected") {
            self.held.push(message);
        }
        if self.steers.is_empty()
            && let Some((status, error)) = self.ended.take()
        {
            out.extend(self.prompt_ended(status, error));
        }
        out
    }

    /// OpenCode is seen working: what it couldn't take before goes in now.
    fn steer_held(&mut self) -> Vec<Out> {
        if !self.takes_steering
            || self.held.is_empty()
            || self.active_prompt.is_none()
            || self.ended.is_some()
            || self.interrupted
        {
            return vec![];
        }
        let Some(session) = self.session_id.clone() else {
            return vec![];
        };
        std::mem::take(&mut self.held)
            .into_iter()
            .flat_map(|message| self.send_steering(message, &session))
            .collect()
    }

    /// The turn's prompt was answered. The turn ends with it, unless a
    /// message sent into it still has to reach the agent.
    fn prompt_ended(&mut self, status: TurnStatus, error: Option<String>) -> Vec<Out> {
        if !self.steers.is_empty() {
            self.ended = Some((status, error));
            return vec![];
        }
        if self.held.is_empty() {
            return self.end_turn(status, error);
        }
        let held = std::mem::take(&mut self.held);
        let mut out = self.close_stream();
        if status == TurnStatus::Completed
            && !self.interrupted
            && let Some(session) = self.session_id.clone()
        {
            let (texts, images): (Vec<_>, Vec<_>) = held.into_iter().unzip();
            out.extend(self.send_prompt(&texts.join("\n\n"), images.concat(), &session));
            return out;
        }
        out.push(Self::notice(
            NoticeLevel::Warning,
            format!(
                "The turn ended before {} read your last message; send it again.",
                self.agent
            ),
        ));
        out.extend(self.end_turn(status, error));
        out
    }

    pub fn interrupt(&mut self) -> Vec<Out> {
        // The prompt is over and only a steering answer is missing: there is
        // nothing left to cancel.
        if self.ended.take().is_some() {
            self.held
                .extend(std::mem::take(&mut self.steers).into_values());
            return self.prompt_ended(TurnStatus::Interrupted, None);
        }
        if self.active_prompt.is_none() {
            if self.autonomous_turn {
                let Some(session) = self.session_id.clone() else {
                    return self.end_turn(TurnStatus::Interrupted, None);
                };
                self.interrupted = true;
                let mut out = vec![Out::Send(Self::notify(
                    "session/cancel",
                    json!({ "sessionId": session }),
                ))];
                out.extend(self.cancel_approvals());
                // No `session/prompt` RPC is in flight to answer `cancelled`.
                out.extend(self.end_turn(TurnStatus::Interrupted, None));
                return out;
            }
            // Not sent yet (session still opening): drop it.
            if self.queued.pop_front().is_some() {
                return vec![Out::Event(HarnessEvent::TurnCompleted {
                    status: TurnStatus::Interrupted,
                    usage: None,
                    error: None,
                })];
            }
            return vec![];
        }
        let Some(session) = self.session_id.clone() else {
            return vec![];
        };
        self.interrupted = true;
        let mut out = vec![Out::Send(Self::notify(
            "session/cancel",
            json!({ "sessionId": session }),
        ))];
        // The client MUST answer pending permission requests with `cancelled`.
        out.extend(self.cancel_approvals());
        out
    }

    fn cancel_approvals(&mut self) -> Vec<Out> {
        let mut ids: Vec<String> = self.approvals.keys().cloned().collect();
        ids.sort();
        let mut out = Vec::new();
        for id in ids {
            if let Some(open) = self.approvals.remove(&id) {
                let result = match open.kind {
                    OpenRequestKind::Permission { .. } => {
                        json!({ "outcome": { "outcome": "cancelled" } })
                    }
                    OpenRequestKind::Elicitation { .. } => json!({ "action": "cancel" }),
                };
                out.push(Out::Send(Self::reply(open.rpc_id, result)));
                out.push(Out::Event(HarnessEvent::RequestResolved { native_id: id }));
            }
        }
        out
    }

    pub fn set_model(&mut self, model: Option<String>) -> Vec<Out> {
        self.model = model;
        if self.session_id.is_none() || self.awaiting_models {
            return vec![]; // applied once the session exists
        }
        self.apply_model(true)
    }

    pub fn set_effort(&mut self, effort: Option<String>) -> Vec<Out> {
        self.effort = effort;
        if self.session_id.is_none()
            || self.awaiting_models
            || self.pending.values().any(|p| *p == Pending::SetModel)
        {
            return vec![];
        }
        self.apply_effort(true)
    }

    pub fn set_permission_mode(&mut self, mode: Option<PermissionMode>) -> Vec<Out> {
        self.mode = mode;
        if self.session_id.is_none() {
            return vec![];
        }
        self.apply_mode(true)
    }

    fn setting_request(&mut self, setting: &Setting, value: &str, kind: Pending) -> Value {
        let session = self.session_id.clone().unwrap_or_default();
        self.settings_in_flight += 1;
        match setting {
            Setting::ConfigOption { id, .. } => self.request(
                kind,
                "session/set_config_option",
                json!({ "sessionId": session, "configId": id, "value": value }),
            ),
            Setting::LegacyMode { .. } => self.request(
                kind,
                "session/set_mode",
                json!({ "sessionId": session, "modeId": value }),
            ),
            Setting::LegacyModel { .. } => self.request(
                kind,
                "session/set_model",
                json!({ "sessionId": session, "modelId": value }),
            ),
        }
    }

    /// Ask the agent to switch to `self.model`, if it offers model selection.
    fn apply_model(&mut self, explicit: bool) -> Vec<Out> {
        let Some(wanted) = self.model.clone() else {
            return vec![];
        };
        let Some(mut setting) = self.model_setting.clone() else {
            return if explicit {
                vec![Self::notice(
                    NoticeLevel::Warning,
                    format!("{} doesn't offer model selection over ACP.", self.agent),
                )]
            } else {
                vec![]
            };
        };
        let Some(value) = resolve_model(&wanted, setting.values()) else {
            return vec![Self::notice(
                NoticeLevel::Warning,
                format!("{} doesn't offer the model `{wanted}`.", self.agent),
            )];
        };
        if setting.current() == value {
            return vec![];
        }
        let req = self.setting_request(&setting, &value, Pending::SetModel);
        setting.set_current(&value);
        self.model_setting = Some(setting);
        vec![Out::Send(req)]
    }

    /// Ask the agent for `self.effort` (or, asked explicitly for none, its
    /// `default`), if the current model offers it.
    fn apply_effort(&mut self, explicit: bool) -> Vec<Out> {
        let Some(mut setting) = self.effort_setting.clone() else {
            return if explicit && self.effort.is_some() {
                vec![Self::notice(
                    NoticeLevel::Warning,
                    format!("{} doesn't offer effort levels over ACP.", self.agent),
                )]
            } else {
                vec![]
            };
        };
        let value = match &self.effort {
            Some(e) if setting.values().contains(e) => e.clone(),
            Some(e) => {
                return if explicit {
                    vec![Self::notice(
                        NoticeLevel::Warning,
                        format!("{}'s model doesn't offer the effort `{e}`.", self.agent),
                    )]
                } else {
                    vec![]
                };
            }
            None if explicit && setting.values().iter().any(|v| v == "default") => {
                "default".to_owned()
            }
            None if explicit => match self.default_effort.as_ref() {
                Some(default) if setting.values().contains(default) => default.clone(),
                _ => return vec![],
            },
            None => return vec![],
        };
        if setting.current() == value {
            return vec![];
        }
        let req = self.setting_request(&setting, &value, Pending::Setting);
        setting.set_current(&value);
        self.effort_setting = Some(setting);
        vec![Out::Send(req)]
    }

    /// Ask the agent to switch to the mode matching `self.mode`.
    fn apply_mode(&mut self, explicit: bool) -> Vec<Out> {
        let Some(mode) = self.mode else {
            return vec![]; // harness default: leave the agent's mode alone
        };
        if self.is_kiro && mode == PermissionMode::FullAccess {
            return vec![]; // applied by the session's policy preset
        }
        let Some(mut setting) = self.mode_setting.clone() else {
            return if explicit {
                vec![Self::notice(
                    NoticeLevel::Warning,
                    format!("{} doesn't offer permission modes over ACP.", self.agent),
                )]
            } else {
                vec![]
            };
        };
        let Some(value) = resolve_mode(mode, setting.values()) else {
            return vec![Self::notice(
                NoticeLevel::Warning,
                format!("{} has no mode matching {mode:?}.", self.agent),
            )];
        };
        if setting.current() == value {
            return vec![];
        }
        let req = self.setting_request(&setting, &value, Pending::Setting);
        setting.set_current(&value);
        self.mode_setting = Some(setting);
        vec![Out::Send(req)]
    }

    pub fn respond(&mut self, request_id: &str, decision: DecisionKind) -> Vec<Out> {
        self.respond_with(request_id, decision, None)
    }

    pub fn respond_with(
        &mut self,
        request_id: &str,
        decision: DecisionKind,
        reply: Option<&RequestReply>,
    ) -> Vec<Out> {
        let Some(open) = self.approvals.remove(request_id) else {
            return vec![];
        };
        let result = match &open.kind {
            OpenRequestKind::Permission { options } => {
                let outcome = match pick_option(options, decision) {
                    Some(option_id) => json!({ "outcome": "selected", "optionId": option_id }),
                    None => json!({ "outcome": "cancelled" }),
                };
                json!({ "outcome": outcome })
            }
            OpenRequestKind::Elicitation { fields } => match decision {
                DecisionKind::AllowOnce | DecisionKind::AllowSession => json!({
                    "action": "accept",
                    "content": encode_elicitation_content(fields, reply),
                }),
                DecisionKind::Deny => json!({ "action": "decline" }),
                DecisionKind::DenyAndStop => json!({ "action": "cancel" }),
            },
        };
        let mut out = vec![
            Out::Send(Self::reply(open.rpc_id, result)),
            Out::Event(HarnessEvent::RequestResolved {
                native_id: request_id.to_owned(),
            }),
        ];
        if decision == DecisionKind::DenyAndStop {
            // PLAN §2.7: reject_once/cancel + session/cancel.
            out.extend(self.interrupt());
        }
        out
    }

    // -- incoming -----------------------------------------------------------

    pub fn on_line(&mut self, line: &str) -> Vec<Out> {
        match serde_json::from_str::<Value>(line) {
            Ok(v) => self.on_value(&v),
            Err(err) => {
                tracing::warn!(%err, "unparseable ACP line");
                vec![]
            }
        }
    }

    pub fn on_value(&mut self, v: &Value) -> Vec<Out> {
        let method = v.get("method").and_then(Value::as_str);
        let params = v.get("params").unwrap_or(&Value::Null);
        match (method, v.get("id")) {
            (Some(m), Some(id)) => self.on_agent_request(m, id.clone(), params),
            (Some("session/update"), None) => self.on_session_update(params),
            (Some(_), None) => vec![],
            (None, Some(id)) => self.on_response(id, v),
            (None, None) => vec![],
        }
    }

    fn on_response(&mut self, id: &Value, v: &Value) -> Vec<Out> {
        let Some(id) = id.as_u64() else {
            return vec![];
        };
        let Some(kind) = self.pending.remove(&id) else {
            return vec![];
        };
        if kind == Pending::Prompt {
            if let Some(usage) = v.pointer("/result/usage").filter(|u| u.is_object()) {
                self.record_prompt_usage(usage);
            }
            if self.active_prompt != Some(id) {
                return vec![];
            }
        }
        if kind == Pending::Steering {
            return self.on_steering_reply(id, v);
        }
        if let Some(err) = v.get("error") {
            return self.on_error(kind, err);
        }
        let result = v.get("result").unwrap_or(&Value::Null);
        match kind {
            Pending::Steering => vec![], // answered above
            Pending::Initialize => {
                let caps = result.get("agentCapabilities").unwrap_or(&Value::Null);
                self.load_session = caps
                    .get("loadSession")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                self.images_ok = caps
                    .pointer("/promptCapabilities/image")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                self.resume_session = caps
                    .pointer("/sessionCapabilities/resume")
                    .is_some_and(|v| !v.is_null());
                self.takes_steering = result
                    .pointer("/_meta/steering/supported")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if self.auth_hint.is_none() {
                    self.auth_hint = result
                        .pointer("/authMethods/0/description")
                        .or_else(|| result.pointer("/authMethods/0/name"))
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                }
                let name = result
                    .pointer("/agentInfo/name")
                    .and_then(Value::as_str)
                    .unwrap_or(&self.agent);
                let version = result
                    .pointer("/agentInfo/version")
                    .and_then(Value::as_str)
                    .unwrap_or("?");
                self.agent_version = result
                    .pointer("/agentInfo/version")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                tracing::info!(
                    agent = %name,
                    %version,
                    load_session = self.load_session,
                    resume = self.resume_session,
                    "ACP agent initialized"
                );
                let mut out = self.open_session();
                if !self.load_session && !self.resume_session {
                    out.push(Out::Event(HarnessEvent::KeepOpen(true)));
                }
                out
            }
            Pending::NewSession | Pending::LoadSession | Pending::ResumeSession => {
                self.replaying = false;
                let session = match kind {
                    Pending::NewSession => result
                        .get("sessionId")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    _ => self.resume.clone().unwrap_or_default(),
                };
                self.session_id = Some(session.clone());
                if self.is_antigravity && !session.is_empty() {
                    self.subagent_notices.push(SubagentNotice::SessionReady {
                        session_id: session,
                        resumed: kind != Pending::NewSession,
                    });
                }
                // A fresh session's cumulative cost starts at zero; a resumed
                // one's is unknown until the first update.
                self.cost_now = (kind == Pending::NewSession).then_some(0.0);
                self.read_settings(result);
                if self.is_kiro && self.model_setting.is_none() {
                    self.awaiting_models = true;
                    return vec![];
                }
                self.session_ready(offered_models(result))
            }
            Pending::Prompt => self.finish_prompt(result),
            Pending::Compact => {
                let mut out = vec![Self::notice(NoticeLevel::Info, "Compacted conversation.")];
                out.extend(self.end_turn(TurnStatus::Completed, None));
                out
            }
            Pending::ContextQuery => {
                if self.want_context
                    && !self.saw_fresh_context
                    && let Some(info) = self.last_kiro_context.clone()
                {
                    self.want_context = false;
                    return vec![Out::QueryReply(Ok(info))];
                }
                vec![]
            }
            Pending::Steer => {
                if result.get("queued").and_then(Value::as_bool) == Some(false) {
                    return vec![Self::notice(
                        NoticeLevel::Warning,
                        format!("{} didn't accept the steering message.", self.agent),
                    )];
                }
                vec![]
            }
            Pending::SetModel | Pending::Setting => {
                self.settings_in_flight = self.settings_in_flight.saturating_sub(1);
                let mut out = Vec::new();
                if result.get("configOptions").is_some() {
                    self.read_settings(result);
                    // After a model switch the effort is back at the
                    // model's default.
                    if !self.pending.values().any(|p| *p == Pending::SetModel) {
                        out.extend(self.apply_effort(false));
                    }
                }
                out.extend(self.flush_queue());
                out
            }
        }
    }

    fn on_error(&mut self, kind: Pending, err: &Value) -> Vec<Out> {
        let msg = err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("request failed")
            .to_owned();
        let code = err.get("code").and_then(Value::as_i64);
        match kind {
            // A lost/unknown session: start fresh rather than failing forever.
            Pending::LoadSession | Pending::ResumeSession => {
                self.replaying = false;
                self.resume = None;
                let mut out = vec![Self::notice(
                    NoticeLevel::Warning,
                    format!(
                        "Couldn't resume the {} session ({msg}); started a new one.",
                        self.agent
                    ),
                )];
                out.extend(self.open_session());
                out
            }
            Pending::Initialize | Pending::NewSession => {
                let mut error = format!("{}: {msg}", self.agent);
                // -32000 = auth_required.
                if code == Some(-32000)
                    && let Some(hint) = &self.auth_hint
                {
                    error.push_str(&format!(" — {hint}"));
                }
                let had_turn = !self.queued.is_empty();
                self.queued.clear();
                self.fatal = Some(error.clone());
                let mut out = Vec::new();
                if had_turn {
                    out.push(Out::Event(HarnessEvent::TurnCompleted {
                        status: TurnStatus::Failed,
                        usage: None,
                        error: Some(error.clone()),
                    }));
                } else {
                    out.push(Self::notice(NoticeLevel::Warning, error.clone()));
                }
                if self.want_context {
                    self.want_context = false;
                    out.push(Out::QueryReply(Err(error)));
                }
                out
            }
            Pending::Compact => {
                self.end_turn(TurnStatus::Failed, Some(format!("{}: {msg}", self.agent)))
            }
            Pending::ContextQuery => {
                if self.want_context {
                    self.want_context = false;
                    return vec![Out::QueryReply(Err(format!("{}: {msg}", self.agent)))];
                }
                vec![]
            }
            Pending::Steering => vec![], // `on_steering_reply`
            Pending::Steer => vec![Self::notice(
                NoticeLevel::Warning,
                format!("{} couldn't steer the turn: {msg}", self.agent),
            )],
            Pending::Prompt => {
                if !self.interrupted
                    && let Some(previous) = self
                        .pending
                        .iter()
                        .filter(|&(_, kind)| *kind == Pending::Prompt)
                        .map(|(&id, _)| id)
                        .max()
                {
                    self.active_prompt = Some(previous);
                    return vec![Self::notice(
                        NoticeLevel::Warning,
                        format!("{} couldn't steer the turn: {msg}", self.agent),
                    )];
                }
                let (status, error) = if self.interrupted {
                    (TurnStatus::Interrupted, None)
                } else {
                    (TurnStatus::Failed, Some(format!("{}: {msg}", self.agent)))
                };
                self.prompt_ended(status, error)
            }
            Pending::SetModel | Pending::Setting => {
                self.settings_in_flight = self.settings_in_flight.saturating_sub(1);
                let mut out = vec![Self::notice(
                    NoticeLevel::Warning,
                    format!("{}: {msg}", self.agent),
                )];
                out.extend(self.flush_queue());
                out
            }
        }
    }

    /// Track the agent's model/mode selectors (`configOptions`, or the legacy
    /// `modes` / `models` states).
    fn read_settings(&mut self, result: &Value) {
        if let Some(options) = result.get("configOptions").and_then(Value::as_array) {
            if self.is_kiro {
                // Switching to a model like Auto removes the effort selector.
                self.effort_setting = None;
                self.default_effort = offered_models(result)
                    .into_iter()
                    .find(|m| m.is_default)
                    .and_then(|m| m.default_effort);
            }
            for opt in options {
                let category = opt
                    .get("category")
                    .and_then(Value::as_str)
                    .or_else(|| opt.get("id").and_then(Value::as_str));
                let Some(setting) = config_select(opt) else {
                    continue;
                };
                match category {
                    Some("model") => self.model_setting = Some(setting),
                    Some("mode") => self.mode_setting = Some(setting),
                    Some("thought_level") => self.effort_setting = Some(setting),
                    _ => {}
                }
            }
        }
        let ids = |list: Option<&Value>, key: &str| -> Vec<String> {
            list.and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|m| m.get(key).and_then(Value::as_str).map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default()
        };
        if self.mode_setting.is_none()
            && let Some(modes) = result.get("modes").filter(|m| m.is_object())
        {
            self.mode_setting = Some(Setting::LegacyMode {
                current: str_at(modes, "currentModeId"),
                values: ids(modes.get("availableModes"), "id"),
            });
        }
        if self.model_setting.is_none()
            && let Some(models) = result.get("models").filter(|m| m.is_object())
        {
            self.model_setting = Some(Setting::LegacyModel {
                current: str_at(models, "currentModelId"),
                values: ids(models.get("availableModels"), "modelId"),
            });
        }
    }

    fn finish_prompt(&mut self, result: &Value) -> Vec<Out> {
        let stop = result
            .get("stopReason")
            .and_then(Value::as_str)
            .unwrap_or("end_turn");
        let (status, error) = match stop {
            _ if self.interrupted && stop != "end_turn" => (TurnStatus::Interrupted, None),
            "cancelled" => (TurnStatus::Interrupted, None),
            "refusal" => (
                TurnStatus::Failed,
                Some(format!("{} refused to continue.", self.agent)),
            ),
            "max_tokens" => (
                TurnStatus::Failed,
                Some(format!("{} stopped: it hit its token limit.", self.agent)),
            ),
            "max_turn_requests" => (
                TurnStatus::Failed,
                Some(format!(
                    "{} stopped: it hit its limit of model requests for one turn.",
                    self.agent
                )),
            ),
            // end_turn, and anything newer than us.
            _ => (TurnStatus::Completed, None),
        };
        self.prompt_ended(status, error)
    }

    fn record_prompt_usage(&mut self, usage: &Value) {
        let tokens = |key| usage.get(key).and_then(Value::as_u64).unwrap_or(0);
        let total = self.turn_usage.get_or_insert_with(Usage::default);
        total.input_tokens = total.input_tokens.saturating_add(tokens("inputTokens"));
        total.output_tokens = total.output_tokens.saturating_add(tokens("outputTokens"));
        total.cache_read_tokens = total
            .cache_read_tokens
            .saturating_add(tokens("cachedReadTokens"));
        total.cache_write_tokens = total
            .cache_write_tokens
            .saturating_add(tokens("cachedWriteTokens"));
    }

    fn end_turn(&mut self, status: TurnStatus, error: Option<String>) -> Vec<Out> {
        let cost = match (self.cost_at_start, self.cost_now) {
            (Some(a), Some(b)) if b >= a => Some(b - a),
            _ => None,
        };
        let usage = match (self.turn_usage.take(), cost) {
            (Some(mut u), cost) => {
                u.cost_usd = cost;
                Some(u)
            }
            (None, Some(cost)) => Some(Usage {
                cost_usd: Some(cost),
                ..Usage::default()
            }),
            (None, None) => None,
        };
        let mut out = self.close_stream();
        // Tool calls the agent never ran (still pending) or never finished.
        let item_status = match status {
            TurnStatus::Completed | TurnStatus::Running => ItemStatus::Completed,
            TurnStatus::Interrupted => ItemStatus::Declined,
            TurnStatus::Failed => ItemStatus::Failed,
        };
        for id in std::mem::take(&mut self.tool_order) {
            let Some(mut tool) = self.tools.remove(&id) else {
                continue;
            };
            if tool.done {
                continue;
            }
            if self.is_antigravity
                && status == TurnStatus::Completed
                && tool.started
                && tool.status.as_deref() == Some("in_progress")
            {
                if is_daemon_tool(&tool) {
                    // Long-running daemons (dev servers, watchers) aren't
                    // blocking work; close the item and remember its id so a
                    // late exit update doesn't create a duplicate row.
                    self.retired_tools.insert(id.clone());
                } else {
                    if !self.background_tools.contains_key(&id) {
                        self.background_order.push(id.clone());
                    }
                    self.background_tools.insert(id, tool);
                    continue;
                }
            }
            if !tool.started {
                out.extend(self.start_tool(&id, &mut tool, true));
            }
            out.push(Out::Event(HarnessEvent::ItemCompleted {
                native_id: id,
                body: Some(tool_body(
                    &tool,
                    &self.cwd,
                    &self.mcp_names(),
                    true,
                    self.is_kiro,
                )),
                tool_result: None,
                status: item_status,
            }));
        }
        self.tools.clear();
        if self.is_antigravity && status == TurnStatus::Interrupted {
            for id in std::mem::take(&mut self.background_order) {
                let Some(tool) = self.background_tools.remove(&id) else {
                    continue;
                };
                self.retired_tools.insert(id.clone());
                out.push(Out::Event(HarnessEvent::ItemCompleted {
                    native_id: id,
                    body: Some(tool_body(
                        &tool,
                        &self.cwd,
                        &self.mcp_names(),
                        true,
                        self.is_kiro,
                    )),
                    tool_result: None,
                    status: ItemStatus::Declined,
                }));
            }
            self.waiting_subagents.clear();
        }
        if self.antigravity_returns_early_on_subagent()
            && status == TurnStatus::Completed
            && !self.launched_subagents.is_empty()
            && self.steps_since_subagent <= 1
        {
            self.waiting_subagents
                .extend(std::mem::take(&mut self.launched_subagents));
        } else {
            self.launched_subagents.clear();
        }
        self.steps_since_subagent = 0;
        let mut ids: Vec<String> = self.approvals.keys().cloned().collect();
        ids.sort();
        for id in ids {
            self.approvals.remove(&id);
            out.push(Out::Event(HarnessEvent::RequestResolved { native_id: id }));
        }
        out.extend(self.sync_background_tasks());
        self.active_prompt = None;
        self.steers.clear();
        self.held.clear();
        self.ended = None;
        self.autonomous_turn = false;
        self.autonomous_spoke = false;
        self.autonomous_settle = false;
        self.pending.retain(|_, kind| *kind != Pending::Prompt);
        self.interrupted = false;
        if self.is_antigravity {
            self.subagent_notices.push(SubagentNotice::TurnEnded {
                waits_for_subagents: !self.antigravity_returns_early_on_subagent()
                    && status == TurnStatus::Completed,
            });
        }
        out.push(Out::Event(HarnessEvent::TurnCompleted {
            status,
            usage,
            error,
        }));
        out.extend(self.flush_queue());
        out
    }

    fn mcp_names(&self) -> Vec<String> {
        self.mcp_servers.iter().map(|s| s.name.clone()).collect()
    }

    // -- session/update -----------------------------------------------------

    fn on_session_update(&mut self, p: &Value) -> Vec<Out> {
        if let (Some(ours), Some(theirs)) = (
            self.session_id.as_deref(),
            p.get("sessionId").and_then(Value::as_str),
        ) && ours != theirs
        {
            return vec![]; // e.g. a subagent's child session
        }
        let u = p.get("update").unwrap_or(&Value::Null);
        let update_kind = u.get("sessionUpdate").and_then(Value::as_str);
        // Slash commands arrive on new and resumed sessions alike (including
        // while `session/load` is replaying history).
        if update_kind == Some("available_commands_update") {
            let commands = available_commands(u, self.is_antigravity, self.is_kiro);
            return if commands.is_empty() {
                vec![]
            } else {
                vec![Out::Event(HarnessEvent::CommandsAvailable(commands))]
            };
        }
        if update_kind == Some("session_info_update") && self.is_kiro {
            if let Some((context_use, info)) = kiro_context_info(u) {
                let mut out = Vec::new();
                if context_use.tokens > 0 {
                    out.push(Out::Event(HarnessEvent::ContextUsed(context_use)));
                }
                self.last_kiro_context = Some(info.clone());
                if self.want_context {
                    self.want_context = false;
                    self.saw_fresh_context = true;
                    out.push(Out::QueryReply(Ok(info)));
                }
                return out;
            }
            if !self.replaying
                && u.pointer("/_meta/kiro/kind").and_then(Value::as_str)
                    == Some("steering_injected")
            {
                return self.close_stream();
            }
            return vec![];
        }
        if self.replaying {
            return vec![]; // history the thread already has
        }
        if self.is_antigravity
            && matches!(update_kind, Some("tool_call" | "tool_call_update"))
            && let Some(id) = u.get("toolCallId").and_then(Value::as_str)
        {
            if self.retired_tools.contains(id) {
                if matches!(
                    u.get("status").and_then(Value::as_str),
                    Some("completed" | "failed")
                ) {
                    self.retired_tools.remove(id);
                }
                return vec![];
            }
            if self.background_tools.contains_key(id) {
                return self.background_tool_update(id, u);
            }
        }
        let mut out = Vec::new();
        if matches!(
            update_kind,
            Some("agent_message_chunk" | "agent_thought_chunk" | "tool_call")
        ) {
            out.extend(self.steer_held());
        }
        if self.is_antigravity && self.active_prompt.is_none() && !self.autonomous_turn {
            let wakes = match update_kind {
                Some("agent_message_chunk" | "agent_thought_chunk") => {
                    !content_text(u.get("content").unwrap_or(&Value::Null)).is_empty()
                }
                Some("tool_call" | "tool_call_update" | "plan") => true,
                _ => false,
            };
            if wakes {
                out.extend(self.begin_autonomous_turn());
            }
        }
        match update_kind {
            Some("agent_message_chunk") => {
                let text = content_text(u.get("content").unwrap_or(&Value::Null));
                if !text.is_empty() && self.autonomous_turn {
                    self.autonomous_spoke = true;
                    self.autonomous_settle = false;
                }
                out.extend(self.chunk(u, DeltaChannel::Text));
            }
            Some("agent_thought_chunk") => {
                let text = content_text(u.get("content").unwrap_or(&Value::Null));
                if !text.is_empty() && self.autonomous_turn {
                    self.autonomous_spoke = false;
                    self.autonomous_settle = false;
                }
                out.extend(self.chunk(u, DeltaChannel::Reasoning));
            }
            Some("tool_call") | Some("tool_call_update") => {
                if self.autonomous_turn {
                    self.autonomous_spoke = false;
                    self.autonomous_settle = false;
                }
                out.extend(self.tool_update(u));
            }
            Some("plan") => {
                if self.autonomous_turn {
                    self.autonomous_settle = false;
                }
                out.extend(self.plan(u));
            }
            Some("current_mode_update") => {
                if let (Some(setting), Some(id)) = (
                    self.mode_setting.as_mut(),
                    u.get("currentModeId").and_then(Value::as_str),
                ) {
                    setting.set_current(id);
                }
            }
            Some("config_option_update") => {
                self.read_settings(u);
                if self.awaiting_models && self.model_setting.is_some() {
                    self.awaiting_models = false;
                    out.extend(self.session_ready(offered_models(u)));
                }
            }
            Some("usage_update") => {
                if u.pointer("/cost/currency").and_then(Value::as_str) == Some("USD") {
                    self.cost_now = u.pointer("/cost/amount").and_then(Value::as_f64);
                }
                if self.is_antigravity {
                    // Antigravity emits `usage_update` once at the end of an
                    // LLM response. Closing the open reply message lets the UI
                    // show "Working…" while waiting on background work before
                    // the next step arrives.
                    if self
                        .stream
                        .as_ref()
                        .is_some_and(|s| s.channel == DeltaChannel::Text)
                    {
                        out.extend(self.close_stream());
                    }
                    let used = u.get("used").and_then(Value::as_u64).unwrap_or(0);
                    if used > 0 && !self.launched_subagents.is_empty() {
                        self.steps_since_subagent += 1;
                    }
                    if self.autonomous_turn
                        && self.active_prompt.is_none()
                        && self.autonomous_spoke
                        && self.approvals.is_empty()
                    {
                        self.autonomous_settle = true;
                    }
                }
                if let Some(tokens) = u.get("used").and_then(Value::as_u64).filter(|t| *t > 0) {
                    out.push(Out::Event(HarnessEvent::ContextUsed(ContextUse {
                        tokens,
                        window: u.get("size").and_then(Value::as_u64),
                    })));
                }
            }
            Some("notice") => {
                let level = match u.get("severity").and_then(Value::as_str) {
                    Some("info") => NoticeLevel::Info,
                    _ => NoticeLevel::Warning,
                };
                let title = str_at(u, "title");
                let text = match u.get("description").and_then(Value::as_str) {
                    Some(d) if !d.is_empty() => format!("{title}: {d}"),
                    _ => title,
                };
                out.push(Self::notice(level, text));
            }
            // user_message_chunk (replay only), session_info_update,
            // compaction…: nothing to show.
            _ => {}
        }
        out
    }

    fn close_stream(&mut self) -> Vec<Out> {
        match self.stream.take() {
            Some(s) => vec![Out::Event(HarnessEvent::ItemCompleted {
                native_id: s.native_id,
                body: None,
                tool_result: None,
                status: ItemStatus::Completed,
            })],
            None => vec![],
        }
    }

    fn chunk(&mut self, u: &Value, channel: DeltaChannel) -> Vec<Out> {
        let text = content_text(u.get("content").unwrap_or(&Value::Null));
        if text.is_empty() {
            return vec![];
        }
        let message_id = u
            .get("messageId")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let mut out = Vec::new();
        let same = self.stream.as_ref().is_some_and(|s| {
            s.channel == channel && (message_id.is_none() || s.message_id == message_id)
        });
        if !same {
            out.extend(self.close_stream());
            self.seq += 1;
            let (prefix, body) = match channel {
                DeltaChannel::Reasoning => (
                    "thought",
                    ItemBody::Reasoning {
                        text: String::new(),
                    },
                ),
                _ => (
                    "msg",
                    ItemBody::AssistantMessage {
                        text: String::new(),
                    },
                ),
            };
            let native_id = format!("acp:{prefix}:{}", self.seq);
            out.push(Out::Event(HarnessEvent::ItemStarted {
                native_id: native_id.clone(),
                body,
                parent: None,
            }));
            self.stream = Some(OpenStream {
                native_id,
                channel,
                message_id,
            });
        }
        if let Some(s) = &self.stream {
            out.push(Out::Event(HarnessEvent::ItemDelta {
                native_id: s.native_id.clone(),
                channel,
                text,
            }));
        }
        out
    }

    fn start_tool(&mut self, id: &str, tool: &mut ToolState, allow_kiro_display: bool) -> Vec<Out> {
        let mut out = self.close_stream();
        tool.started = true;
        out.push(Out::Event(HarnessEvent::ItemStarted {
            native_id: id.to_owned(),
            body: tool_body(
                tool,
                &self.cwd,
                &self.mcp_names(),
                allow_kiro_display,
                self.is_kiro,
            ),
            parent: None,
        }));
        out
    }

    fn tool_update(&mut self, u: &Value) -> Vec<Out> {
        let Some(id) = u
            .get("toolCallId")
            .and_then(Value::as_str)
            .map(str::to_owned)
        else {
            return vec![];
        };
        let mut tool = match self.tools.remove(&id) {
            Some(t) => t,
            None => {
                self.tool_order.push(id.clone());
                ToolState::default()
            }
        };
        tool.merge(u);
        let mut out = Vec::new();
        if tool.done {
            self.tools.insert(id, tool);
            return out;
        }
        // Agents announce calls as `pending` before their input is known;
        // show them once they run (or ask for approval).
        if !tool.started && (!tool.is_pending() || tool.is_finished()) {
            out.extend(self.start_tool(&id, &mut tool, true));
            if self.is_antigravity && tool.name.as_deref() == Some("invoke_subagent") {
                let role = tool
                    .raw_input
                    .get("Role")
                    .or_else(|| tool.raw_input.get("role"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let prompt = tool
                    .raw_input
                    .get("Prompt")
                    .or_else(|| tool.raw_input.get("prompt"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                self.subagent_notices.push(SubagentNotice::Launched {
                    tool_call_id: id.clone(),
                    role,
                    prompt,
                });
            }
        }
        if tool.started && !tool.is_finished() {
            // Stream growing text output (content replaces on each update).
            let text = tool_output(&tool, &self.cwd);
            if let Some(suffix) = text.strip_prefix(tool.streamed.as_str())
                && !suffix.is_empty()
            {
                out.push(Out::Event(HarnessEvent::ItemDelta {
                    native_id: id.clone(),
                    channel: DeltaChannel::Output,
                    text: suffix.to_owned(),
                }));
                tool.streamed = text;
            }
        }
        if tool.started && tool.is_finished() {
            tool.done = true;
            let failed = tool.status.as_deref() == Some("failed");
            if self.antigravity_returns_early_on_subagent() && !failed {
                match tool.name.as_deref() {
                    Some("invoke_subagent") => {
                        self.launched_subagents.push(subagent_label(&tool));
                        self.steps_since_subagent = 0;
                    }
                    Some("manage_subagents")
                        if matches!(
                            tool.raw_input.get("Action").and_then(Value::as_str),
                            Some("kill" | "kill_all")
                        ) =>
                    {
                        self.launched_subagents.clear();
                    }
                    _ => {}
                }
            }
            if self.is_antigravity {
                match tool.name.as_deref() {
                    Some("invoke_subagent") if !failed => {
                        // Antigravity's `invoke_subagent` returns immediately
                        // while the subagent runs in the background; keep the
                        // item open with a launch receipt until its transcript
                        // finishes (or `manage_subagents` kills it).
                        out.push(Out::Event(HarnessEvent::ToolOutput {
                            native_id: id.clone(),
                            result: ToolResult {
                                output: "Async agent launched".to_owned(),
                                is_error: false,
                                images: Vec::new(),
                            },
                        }));
                        self.tools.insert(id, tool);
                        return out;
                    }
                    Some("invoke_subagent") => {
                        self.subagent_notices.push(SubagentNotice::LaunchFailed {
                            tool_call_id: id.clone(),
                        });
                    }
                    Some("send_message") if !failed => {
                        if let Some(recipient) = tool
                            .raw_input
                            .get("Recipient")
                            .or_else(|| tool.raw_input.get("recipient"))
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            self.subagent_notices.push(SubagentNotice::SentMessage {
                                recipient: recipient.to_owned(),
                            });
                        }
                    }
                    Some("manage_subagents") if !failed => {
                        match tool.raw_input.get("Action").and_then(Value::as_str) {
                            Some("kill_all") => {
                                self.subagent_notices.push(SubagentNotice::Killed {
                                    conversation_ids: None,
                                });
                            }
                            Some("kill") => {
                                let ids = tool
                                    .raw_input
                                    .get("ConversationIds")
                                    .and_then(Value::as_array)
                                    .map(|a| {
                                        a.iter()
                                            .filter_map(Value::as_str)
                                            .map(str::to_owned)
                                            .collect::<Vec<_>>()
                                    })
                                    .unwrap_or_default();
                                if !ids.is_empty() {
                                    self.subagent_notices.push(SubagentNotice::Killed {
                                        conversation_ids: Some(ids),
                                    });
                                }
                            }
                            _ => {}
                        }
                    }
                    _ => {}
                }
            }
            out.push(Out::Event(HarnessEvent::ItemCompleted {
                native_id: id.clone(),
                body: Some(tool_body(
                    &tool,
                    &self.cwd,
                    &self.mcp_names(),
                    true,
                    self.is_kiro,
                )),
                tool_result: Some(ToolResult {
                    output: tool_output(&tool, &self.cwd),
                    is_error: failed,
                    images: tool_images(&tool),
                }),
                status: if failed {
                    ItemStatus::Failed
                } else {
                    ItemStatus::Completed
                },
            }));
        }
        self.tools.insert(id, tool);
        out
    }

    /// Update a tool call that stayed running in the background past `end_turn`.
    fn background_tool_update(&mut self, id: &str, u: &Value) -> Vec<Out> {
        let Some(mut tool) = self.background_tools.remove(id) else {
            return vec![];
        };
        tool.merge(u);
        let mut out = Vec::new();
        if !tool.is_finished() {
            let text = tool_output(&tool, &self.cwd);
            if let Some(suffix) = text.strip_prefix(tool.streamed.as_str())
                && !suffix.is_empty()
            {
                out.push(Out::Event(HarnessEvent::ItemDelta {
                    native_id: id.to_owned(),
                    channel: DeltaChannel::Output,
                    text: suffix.to_owned(),
                }));
                tool.streamed = text;
            }
            self.background_tools.insert(id.to_owned(), tool);
            return out;
        }
        let failed = tool.status.as_deref() == Some("failed");
        self.background_order.retain(|existing| existing != id);
        out.push(Out::Event(HarnessEvent::ItemCompleted {
            native_id: id.to_owned(),
            body: Some(tool_body(
                &tool,
                &self.cwd,
                &self.mcp_names(),
                true,
                self.is_kiro,
            )),
            tool_result: Some(ToolResult {
                output: tool_output(&tool, &self.cwd),
                is_error: failed,
                images: tool_images(&tool),
            }),
            status: if failed {
                ItemStatus::Failed
            } else {
                ItemStatus::Completed
            },
        }));
        out.extend(self.sync_background_tasks());
        out
    }

    fn plan(&mut self, u: &Value) -> Vec<Out> {
        let entries = u
            .get("entries")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let todos: Vec<Value> = entries
            .iter()
            .map(|e| {
                json!({
                    "content": str_at(e, "content"),
                    "status": e.get("status").and_then(Value::as_str).unwrap_or("pending"),
                    "priority": e.get("priority").and_then(Value::as_str).unwrap_or("medium"),
                })
            })
            .collect();
        let done = todos.iter().filter(|t| t["status"] == "completed").count();
        let checklist = todos
            .iter()
            .map(|t| {
                let mark = match t["status"].as_str() {
                    Some("completed") => "[x]",
                    Some("in_progress") => "[~]",
                    _ => "[ ]",
                };
                format!("{mark} {}", t["content"].as_str().unwrap_or_default())
            })
            .collect::<Vec<_>>()
            .join("\n");
        let mut out = self.close_stream();
        self.seq += 1;
        let native_id = format!("acp:plan:{}", self.seq);
        out.push(Out::Event(HarnessEvent::ItemStarted {
            native_id: native_id.clone(),
            body: ItemBody::ToolCall {
                tool: "Plan".into(),
                tool_kind: ToolKind::Todo,
                title: format!("{done}/{} done", todos.len()),
                input: json!({ "todos": todos }),
                output: None,
                is_error: false,
                images: Vec::new(),
            },
            parent: None,
        }));
        out.push(Out::Event(HarnessEvent::ItemCompleted {
            native_id,
            body: None,
            tool_result: Some(ToolResult {
                output: checklist,
                is_error: false,
                images: Vec::new(),
            }),
            status: ItemStatus::Completed,
        }));
        out
    }

    // -- agent → client requests --------------------------------------------

    fn on_agent_request(&mut self, method: &str, id: Value, p: &Value) -> Vec<Out> {
        match method {
            "session/request_permission" => self.permission(id, p),
            "elicitation/create" => self.elicitation(id, p),
            _ => {
                // fs/* and terminal/* are not advertised; anything else is
                // newer than us. Answer so the agent never blocks.
                vec![Out::Send(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": -32601, "message": format!("Agentloft does not handle {method}") },
                }))]
            }
        }
    }

    fn elicitation(&mut self, rpc_id: Value, p: &Value) -> Vec<Out> {
        if p.get("mode").and_then(Value::as_str) != Some("form") {
            return vec![Out::Send(json!({
                "jsonrpc": "2.0",
                "id": rpc_id,
                "error": { "code": -32602, "message": "Agentloft only supports form elicitation" },
            }))];
        }
        let (questions, fields) = match parse_elicitation_form(p) {
            Ok(parsed) => parsed,
            Err(msg) => {
                return vec![Out::Send(json!({
                    "jsonrpc": "2.0",
                    "id": rpc_id,
                    "error": { "code": -32602, "message": msg },
                }))];
            }
        };
        let mut out = Vec::new();
        if self.is_antigravity {
            if self.active_prompt.is_none() && !self.autonomous_turn {
                out.extend(self.begin_autonomous_turn());
            }
            self.autonomous_settle = false;
        }
        out.extend(self.close_stream());
        let tool_id = p
            .get("toolCallId")
            .and_then(Value::as_str)
            .map(str::to_owned);
        if let Some(id) = &tool_id
            && let Some(mut tool) = self.tools.remove(id)
        {
            if !tool.started {
                out.extend(self.start_tool(id, &mut tool, true));
            }
            self.tools.insert(id.clone(), tool);
        }
        let native_id = id_string(&rpc_id);
        let first = questions
            .first()
            .map(|q| q.question.as_str())
            .unwrap_or_default();
        let title = if first.is_empty() {
            format!("{} has a question", self.agent)
        } else {
            format!("{}: {}", self.agent, one_line(first, 200))
        };
        self.approvals.insert(
            native_id.clone(),
            OpenRequest {
                rpc_id,
                kind: OpenRequestKind::Elicitation { fields },
            },
        );
        out.push(Out::Event(HarnessEvent::RequestOpened {
            native_id,
            kind: RequestKind::Question,
            title,
            detail: json!({ "questions": questions }),
            options: vec![
                DecisionKind::AllowOnce,
                DecisionKind::Deny,
                DecisionKind::DenyAndStop,
            ],
            related_item: tool_id,
        }));
        out
    }

    fn permission(&mut self, rpc_id: Value, p: &Value) -> Vec<Out> {
        let options: Vec<(String, String)> = p
            .get("options")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|o| {
                        Some((
                            o.get("kind")?.as_str()?.to_owned(),
                            o.get("optionId")?.as_str()?.to_owned(),
                        ))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let call = p.get("toolCall").unwrap_or(&Value::Null);
        let tool_id = call
            .get("toolCallId")
            .and_then(Value::as_str)
            .map(str::to_owned);

        let mut out = Vec::new();
        if self.is_antigravity {
            if self.active_prompt.is_none() && !self.autonomous_turn {
                out.extend(self.begin_autonomous_turn());
            }
            self.autonomous_settle = false;
        }
        let mut tool = tool_id
            .as_ref()
            .and_then(|id| self.tools.remove(id))
            .unwrap_or_default();
        let status = tool.status.clone();
        tool.merge(call);
        // Kiro's display title is not a tool identity. Its permission
        // request identifies the MCP server and tool separately.
        if let Some(mcp) = p.pointer("/_meta/kiro/mcpTool")
            && mcp.get("version").and_then(Value::as_u64) == Some(1)
            && let Some(server) = mcp.pointer("/identity/serverName").and_then(Value::as_str)
            && self.mcp_servers.iter().any(|s| s.name == server)
            && let Some(name) = mcp
                .pointer("/identity/toolName")
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty())
        {
            tool.name = Some(format!("mcp__{server}__{name}"));
        }
        if !tool.started {
            // Asking for approval: show the call now.
            tool.status = Some("pending".into());
        } else {
            tool.status = status;
        }
        if let Some(id) = &tool_id
            && !self.tool_order.contains(id)
        {
            self.tool_order.push(id.clone());
        }
        let mcp_names = self.mcp_names();
        let body = tool_body(&tool, &self.cwd, &mcp_names, false, self.is_kiro);

        // Our own MCP server's tools (browser, thread reading) are pre-approved.
        if let ItemBody::ToolCall { tool: name, .. } = &body
            && let Some(server) = name
                .strip_prefix("mcp__")
                .and_then(|r| r.split("__").next())
            && self.auto_allow_mcp.iter().any(|s| s == server)
            && let Some(option_id) = pick_option(&options, DecisionKind::AllowOnce)
        {
            if let Some(id) = tool_id {
                self.tools.insert(id, tool);
            }
            out.push(Out::Send(Self::reply(
                rpc_id,
                json!({ "outcome": { "outcome": "selected", "optionId": option_id } }),
            )));
            return out;
        }

        if let Some(id) = &tool_id {
            if !tool.started {
                out.extend(self.start_tool(id, &mut tool, false));
            }
            self.tools.insert(id.clone(), tool);
        }

        let ItemBody::ToolCall {
            tool: name,
            tool_kind,
            title,
            input,
            ..
        } = body
        else {
            return out;
        };
        let native_id = id_string(&rpc_id);
        let request_title = match tool_kind {
            ToolKind::Command => format!(
                "Shell: {}",
                one_line(
                    input
                        .get("command")
                        .and_then(Value::as_str)
                        .unwrap_or(&title),
                    200,
                )
            ),
            ToolKind::FileChange => format!(
                "{name}: {}",
                one_line(
                    &input
                        .get("file_path")
                        .and_then(Value::as_str)
                        .map(|f| relative(f, &self.cwd))
                        .unwrap_or_else(|| title.clone()),
                    200,
                )
            ),
            ToolKind::Mcp => {
                let rest = name.strip_prefix("mcp__").unwrap_or(&name);
                format!("MCP: {}", rest.replacen("__", " · ", 1))
            }
            _ => format!("{name}: {}", one_line(&title, 200)),
        };
        let mut detail = json!({ "tool": name, "input": input, "decision_reason": Value::Null });
        let diff = diff_text(call.get("content"), &self.cwd);
        if !diff.is_empty() {
            detail["diff"] = json!(diff);
        }
        let mut canonical = Vec::new();
        let has = |k: &str| options.iter().any(|(kind, _)| kind == k);
        if has("allow_once") {
            canonical.push(DecisionKind::AllowOnce);
        }
        if has("allow_always") {
            canonical.push(DecisionKind::AllowSession);
        }
        if has("reject_once") || has("reject_always") {
            canonical.push(DecisionKind::Deny);
        }
        // Rejecting and cancelling the turn works with any agent.
        canonical.push(DecisionKind::DenyAndStop);
        if canonical.len() == 1 && options.is_empty() {
            canonical.insert(0, DecisionKind::AllowOnce);
        }
        self.approvals.insert(
            native_id.clone(),
            OpenRequest {
                rpc_id,
                kind: OpenRequestKind::Permission { options },
            },
        );
        out.push(Out::Event(HarnessEvent::RequestOpened {
            native_id,
            kind: if tool_kind == ToolKind::FileChange {
                RequestKind::FileChangeApproval
            } else {
                RequestKind::ToolApproval
            },
            title: request_title,
            detail,
            options: canonical,
            related_item: tool_id,
        }));
        out
    }
}

// -- helpers -----------------------------------------------------------------

fn id_string(id: &Value) -> String {
    match id {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn str_at(v: &Value, key: &str) -> String {
    v.get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn is_empty(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::Object(m) => m.is_empty(),
        _ => false,
    }
}

/// A `select` config option → setting (grouped or flat option lists).
fn config_select(opt: &Value) -> Option<Setting> {
    if opt.get("type").and_then(Value::as_str) != Some("select") {
        return None;
    }
    let mut values = Vec::new();
    for o in opt.get("options").and_then(Value::as_array)? {
        match o.get("options").and_then(Value::as_array) {
            Some(group) => values.extend(
                group
                    .iter()
                    .filter_map(|g| g.get("value").and_then(Value::as_str).map(str::to_owned)),
            ),
            None => values.extend(o.get("value").and_then(Value::as_str).map(str::to_owned)),
        }
    }
    Some(Setting::ConfigOption {
        id: opt.get("id").and_then(Value::as_str)?.to_owned(),
        current: str_at(opt, "currentValue"),
        values,
    })
}

/// Exact id, or `provider/<id>` when the user named a bare model.
fn resolve_model(wanted: &str, values: &[String]) -> Option<String> {
    if values.is_empty() || values.iter().any(|v| v == wanted) {
        return Some(wanted.to_owned());
    }
    values
        .iter()
        .find(|v| v.rsplit('/').next() == Some(wanted))
        .cloned()
}

fn norm(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// Map a canonical permission mode onto the agent's own mode ids (PLAN §2.7).
/// Falls back to the agent's normal mode — never to a more permissive one.
fn resolve_mode(mode: PermissionMode, values: &[String]) -> Option<String> {
    const NORMAL: &[&str] = &["default", "build", "agent", "code", "normal"];
    let preferred: &[&str] = match mode {
        PermissionMode::ReadOnly => &["plan", "readonly"],
        PermissionMode::AskAll => &["default", "manual", "ask"],
        PermissionMode::AcceptEdits => &["acceptedits", "autoedit"],
        PermissionMode::Auto => &["auto", "autoedit", "acceptedits"],
        PermissionMode::FullAccess => &["yolo", "bypasspermissions", "fullaccess"],
    };
    let find = |names: &[&str]| {
        names
            .iter()
            .find_map(|n| values.iter().find(|v| norm(v) == *n))
            .cloned()
    };
    find(preferred).or_else(|| {
        (mode != PermissionMode::ReadOnly)
            .then(|| find(NORMAL))
            .flatten()
    })
}

/// Pick the agent's option id for a canonical decision.
fn pick_option(options: &[(String, String)], decision: DecisionKind) -> Option<String> {
    let order: &[&str] = match decision {
        DecisionKind::AllowOnce => &["allow_once", "allow_always"],
        DecisionKind::AllowSession => &["allow_always", "allow_once"],
        DecisionKind::Deny | DecisionKind::DenyAndStop => &["reject_once", "reject_always"],
    };
    order.iter().find_map(|k| {
        options
            .iter()
            .find(|(kind, _)| kind == k)
            .map(|(_, id)| id.clone())
    })
}

/// Split trailing ASCII digits so `q1, q2, …, q10` sort numerically rather
/// than lexicographically (`q1, q10, q2`).
fn natural_key(s: &str) -> (&str, Option<u64>) {
    let digits_start = s.rfind(|c: char| !c.is_ascii_digit()).map_or(0, |i| i + 1);
    if digits_start < s.len()
        && let Ok(n) = s[digits_start..].parse::<u64>()
    {
        return (&s[..digits_start], Some(n));
    }
    (s, None)
}

fn titled_enum_options(arr: &[Value]) -> Option<Vec<(QuestionOption, String)>> {
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let const_val = item.get("const").and_then(Value::as_str)?.to_owned();
        let title = item
            .get("title")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(&const_val)
            .to_owned();
        let description = str_at(item, "description");
        out.push((
            QuestionOption {
                label: title,
                description,
            },
            const_val,
        ));
    }
    (!out.is_empty()).then_some(out)
}

fn plain_enum_options(arr: &[Value]) -> Option<Vec<(QuestionOption, String)>> {
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let s = item.as_str()?.to_owned();
        out.push((
            QuestionOption {
                label: s.clone(),
                description: String::new(),
            },
            s,
        ));
    }
    (!out.is_empty()).then_some(out)
}

fn single_select_options(prop: &Value) -> Option<Vec<(QuestionOption, String)>> {
    let ty = prop.get("type").and_then(Value::as_str);
    if !matches!(ty, None | Some("string")) {
        return None;
    }
    if let Some(arr) = prop.get("oneOf").and_then(Value::as_array) {
        return titled_enum_options(arr);
    }
    if let Some(arr) = prop.get("enum").and_then(Value::as_array) {
        return plain_enum_options(arr);
    }
    None
}

fn multi_select_options(prop: &Value) -> Option<Vec<(QuestionOption, String)>> {
    if prop.get("type").and_then(Value::as_str) != Some("array") {
        return None;
    }
    let items = prop.get("items")?;
    let item_ty = items.get("type").and_then(Value::as_str);
    if !matches!(item_ty, None | Some("string")) {
        return None;
    }
    if let Some(arr) = items.get("anyOf").and_then(Value::as_array) {
        return titled_enum_options(arr);
    }
    if let Some(arr) = items.get("enum").and_then(Value::as_array) {
        return plain_enum_options(arr);
    }
    None
}

fn is_plain_string_schema(prop: &Value) -> bool {
    prop.get("type").and_then(Value::as_str) == Some("string")
        && prop.get("oneOf").is_none()
        && prop.get("enum").is_none()
}

/// Parse an ACP `elicitation/create` (`mode: "form"`) request into canonical
/// `Question`s and field encoders for mapping the user's answers back.
fn parse_elicitation_form(p: &Value) -> Result<(Vec<Question>, Vec<ElicitationField>), String> {
    let schema = p
        .get("requestedSchema")
        .filter(|v| v.is_object())
        .ok_or_else(|| "elicitation/create requires requestedSchema".to_owned())?;
    if let Some(ty) = schema.get("type").and_then(Value::as_str)
        && ty != "object"
    {
        return Err(format!("unsupported requestedSchema.type `{ty}`"));
    }
    let props = schema
        .get("properties")
        .and_then(Value::as_object)
        .filter(|m| !m.is_empty())
        .ok_or_else(|| {
            "elicitation/create requires non-empty requestedSchema.properties".to_owned()
        })?;
    let required: HashSet<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();

    let mut keys: Vec<&String> = props.keys().collect();
    keys.sort_by(|a, b| (natural_key(a), a.as_str()).cmp(&(natural_key(b), b.as_str())));

    // Pair `<key>` select fields with optional `<key>_other` string fields
    // (Antigravity's `ask_question` schema) into a single `allow_other` question.
    let mut paired_other: HashMap<&str, String> = HashMap::new();
    let mut consumed_other: HashSet<String> = HashSet::new();
    for key in &keys {
        let prop = &props[*key];
        if single_select_options(prop).is_none() && multi_select_options(prop).is_none() {
            continue;
        }
        let other_key = format!("{key}_other");
        if !required.contains(other_key.as_str())
            && let Some(other_prop) = props.get(&other_key)
            && is_plain_string_schema(other_prop)
        {
            paired_other.insert(key.as_str(), other_key.clone());
            consumed_other.insert(other_key);
        }
    }

    let active_keys: Vec<&String> = keys
        .into_iter()
        .filter(|k| !consumed_other.contains(k.as_str()))
        .collect();
    let total = active_keys.len();
    let message = str_at(p, "message").trim().to_owned();

    let mut questions = Vec::with_capacity(total);
    let mut fields = Vec::with_capacity(total);

    for key in active_keys {
        let prop = &props[key];
        let other_key = paired_other.get(key.as_str()).cloned();
        let (options, multi_select, allow_other, kind) =
            if let Some(opts) = single_select_options(prop) {
                let (q_opts, pairs): (Vec<_>, Vec<_>) = opts
                    .into_iter()
                    .map(|(opt, val)| {
                        let pair = (opt.label.clone(), val);
                        (opt, pair)
                    })
                    .unzip();
                let allow_other = other_key.is_some();
                (
                    q_opts,
                    false,
                    allow_other,
                    ElicitationFieldKind::SingleSelect {
                        options: pairs,
                        other_key,
                    },
                )
            } else if let Some(opts) = multi_select_options(prop) {
                let (q_opts, pairs): (Vec<_>, Vec<_>) = opts
                    .into_iter()
                    .map(|(opt, val)| {
                        let pair = (opt.label.clone(), val);
                        (opt, pair)
                    })
                    .unzip();
                let allow_other = other_key.is_some();
                (
                    q_opts,
                    true,
                    allow_other,
                    ElicitationFieldKind::MultiSelect {
                        options: pairs,
                        other_key,
                    },
                )
            } else {
                match prop.get("type").and_then(Value::as_str) {
                    Some("boolean") => (
                        vec![
                            QuestionOption {
                                label: "Yes".into(),
                                description: String::new(),
                            },
                            QuestionOption {
                                label: "No".into(),
                                description: String::new(),
                            },
                        ],
                        false,
                        false,
                        ElicitationFieldKind::Boolean,
                    ),
                    Some("string") => (vec![], false, true, ElicitationFieldKind::String),
                    Some("integer") => (vec![], false, true, ElicitationFieldKind::Integer),
                    Some("number") => (vec![], false, true, ElicitationFieldKind::Number),
                    other => {
                        return Err(format!(
                            "unsupported elicitation schema for `{key}` (type: {})",
                            other.unwrap_or("missing")
                        ));
                    }
                }
            };

        let raw_title = str_at(prop, "title").trim().to_owned();
        let raw_desc = str_at(prop, "description").trim().to_owned();
        let (header, question) = if total == 1 {
            let q = match (raw_title.is_empty(), raw_desc.is_empty()) {
                (false, false) => format!("{raw_title} — {raw_desc}"),
                (false, true) => raw_title,
                (true, false) => raw_desc,
                (true, true) => {
                    if !message.is_empty() {
                        message.clone()
                    } else {
                        key.clone()
                    }
                }
            };
            (String::new(), q)
        } else {
            match (raw_title.is_empty(), raw_desc.is_empty()) {
                (false, false) if raw_title.chars().count() <= 24 => (raw_title, raw_desc),
                (false, false) => (String::new(), format!("{raw_title} — {raw_desc}")),
                (false, true) => {
                    let header = if !raw_title.ends_with('?') && raw_title.chars().count() <= 24 {
                        raw_title.clone()
                    } else {
                        String::new()
                    };
                    (header, raw_title)
                }
                (true, false) => (String::new(), raw_desc),
                (true, true) => (String::new(), key.clone()),
            }
        };

        questions.push(Question {
            id: key.clone(),
            header,
            question,
            options,
            multi_select,
            allow_other,
            secret: false,
        });
        fields.push(ElicitationField {
            key: key.clone(),
            kind,
        });
    }

    Ok((questions, fields))
}

fn encode_elicitation_content(fields: &[ElicitationField], reply: Option<&RequestReply>) -> Value {
    let mut map = Map::new();
    let answers = reply.map(|r| r.answers.as_slice()).unwrap_or(&[]);
    for field in fields {
        let Some(qa) = answers.iter().find(|a| a.id == field.key) else {
            continue;
        };
        if qa.answers.is_empty() {
            continue;
        }
        match &field.kind {
            ElicitationFieldKind::SingleSelect { options, other_key } => {
                let mut picked: Option<&str> = None;
                let mut other: Vec<&str> = Vec::new();
                for ans in &qa.answers {
                    if picked.is_none()
                        && let Some((_, val)) = options.iter().find(|(label, _)| label == ans)
                    {
                        picked = Some(val.as_str());
                    } else {
                        other.push(ans.as_str());
                    }
                }
                if let Some(val) = picked {
                    map.insert(field.key.clone(), json!(val));
                }
                if !other.is_empty() {
                    let joined = other.join(", ");
                    if let Some(ok) = other_key {
                        map.insert(ok.clone(), json!(joined));
                    } else if picked.is_none() {
                        map.insert(field.key.clone(), json!(joined));
                    }
                }
            }
            ElicitationFieldKind::MultiSelect { options, other_key } => {
                let mut picked: Vec<&str> = Vec::new();
                let mut other: Vec<&str> = Vec::new();
                for ans in &qa.answers {
                    if let Some((_, val)) = options.iter().find(|(label, _)| label == ans) {
                        picked.push(val.as_str());
                    } else {
                        other.push(ans.as_str());
                    }
                }
                if !picked.is_empty() || other_key.is_none() {
                    map.insert(field.key.clone(), json!(picked));
                }
                if !other.is_empty()
                    && let Some(ok) = other_key
                {
                    map.insert(ok.clone(), json!(other.join(", ")));
                }
            }
            ElicitationFieldKind::Boolean => {
                let yes = qa.answers.first().is_some_and(|a| {
                    a.eq_ignore_ascii_case("yes") || a.eq_ignore_ascii_case("true")
                });
                map.insert(field.key.clone(), json!(yes));
            }
            ElicitationFieldKind::String => {
                map.insert(field.key.clone(), json!(qa.answers.join(", ")));
            }
            ElicitationFieldKind::Integer => {
                let text = qa.answers.first().map(|s| s.trim()).unwrap_or_default();
                let val = match text.parse::<i64>() {
                    Ok(n) => json!(n),
                    Err(_) => json!(text),
                };
                map.insert(field.key.clone(), val);
            }
            ElicitationFieldKind::Number => {
                let text = qa.answers.first().map(|s| s.trim()).unwrap_or_default();
                let val = match text.parse::<f64>().ok().filter(|n| n.is_finite()) {
                    Some(n) => json!(n),
                    None => json!(text),
                };
                map.insert(field.key.clone(), val);
            }
        }
    }
    Value::Object(map)
}

/// Text of a `ContentBlock` (text and resource links; media is skipped).
fn content_text(block: &Value) -> String {
    match block.get("type").and_then(Value::as_str) {
        Some("text") => str_at(block, "text"),
        Some("resource_link") => {
            let uri = str_at(block, "uri");
            let name = block.get("name").and_then(Value::as_str).unwrap_or(&uri);
            format!("[{name}]({uri})")
        }
        Some("resource") => block
            .pointer("/resource/text")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        _ => String::new(),
    }
}

fn relative(path: &str, cwd: &str) -> String {
    let prefix = format!("{}/", cwd.trim_end_matches('/'));
    path.strip_prefix(&prefix).unwrap_or(path).to_owned()
}

/// Minimal unified diff of a whole-text replacement (no context lines).
fn unified_diff(path: &str, old: &str, new: &str) -> String {
    let a: Vec<&str> = old.lines().collect();
    let b: Vec<&str> = new.lines().collect();
    let head = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let tail = a[head..]
        .iter()
        .rev()
        .zip(b[head..].iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    let (del, add) = (&a[head..a.len() - tail], &b[head..b.len() - tail]);
    // A zero-length range starts at the line before it.
    let start = |n: usize| if n == 0 { head } else { head + 1 };
    let mut out = format!(
        "--- a/{path}\n+++ b/{path}\n@@ -{},{} +{},{} @@\n",
        start(del.len()),
        del.len(),
        start(add.len()),
        add.len()
    );
    for l in del {
        out.push_str(&format!("-{l}\n"));
    }
    for l in add {
        out.push_str(&format!("+{l}\n"));
    }
    out
}

/// Unified diffs for the `diff` blocks of a tool call's content.
fn diff_text(content: Option<&Value>, cwd: &str) -> String {
    content
        .and_then(Value::as_array)
        .map(|blocks| {
            blocks
                .iter()
                .filter(|b| b.get("type").and_then(Value::as_str) == Some("diff"))
                .map(|b| {
                    unified_diff(
                        &relative(loft_config::drop_drive_slash(&str_at(b, "path")), cwd),
                        b.get("oldText").and_then(Value::as_str).unwrap_or_default(),
                        &str_at(b, "newText"),
                    )
                })
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

/// The pictures among a tool call's content blocks (an image it read, a
/// screenshot).
fn tool_images(tool: &ToolState) -> Vec<loft_harness::ToolImage> {
    tool.content
        .iter()
        .filter(|b| b.get("type").and_then(Value::as_str) == Some("content"))
        .filter_map(|b| loft_harness::ToolImage::from_block(b.get("content")?))
        .collect()
}

/// Output text of a tool call: its content blocks (text, then diffs), else a
/// textual `rawOutput`.
fn tool_output(tool: &ToolState, cwd: &str) -> String {
    let text: Vec<String> = tool
        .content
        .iter()
        .filter(|b| b.get("type").and_then(Value::as_str) == Some("content"))
        .map(|b| content_text(b.get("content").unwrap_or(&Value::Null)))
        .filter(|t| !t.is_empty())
        .collect();
    let mut out = text.join("\n");
    let diff = diff_text(Some(&Value::Array(tool.content.clone())), cwd);
    if !diff.is_empty() {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&diff);
    }
    if out.is_empty() {
        out = match &tool.raw_output {
            Value::String(s) => s.clone(),
            v => ["output", "stdout", "content", "result"]
                .iter()
                .find_map(|k| v.get(*k).and_then(Value::as_str))
                .unwrap_or_default()
                .to_owned(),
        };
    }
    out
}

/// `mcp__<server>__<tool>` for MCP tools of servers we attached. Agents name
/// them differently: Claude-style `mcp__server__tool`, OpenCode
/// `server_tool`, Antigravity `mcp_server_tool`, Gemini
/// `tool (server MCP Server)`, and Kiro `@server/tool` (with
/// `_meta.kiro.serverName`).
///
/// `allow_kiro_display` must be `false` for `session/request_permission`:
/// Kiro permission auto-approval requires `_meta.kiro.mcpTool` identity.
fn mcp_tool_name(
    tool: &ToolState,
    servers: &[String],
    allow_kiro_display: bool,
    is_kiro: bool,
) -> Option<String> {
    let name = tool.name.as_deref().unwrap_or_default();
    for candidate in [name, tool.title.as_str()] {
        if let Some(rest) = candidate.strip_prefix("mcp__")
            && rest.contains("__")
        {
            return Some(candidate.to_owned());
        }
    }
    for server in servers {
        for candidate in [name, tool.title.as_str()] {
            if let Some(t) = candidate
                .strip_prefix(&format!("mcp_{server}_"))
                .or_else(|| candidate.strip_prefix(&format!("{server}_")))
                && !t.is_empty()
                && !t.contains(' ')
            {
                return Some(format!("mcp__{server}__{t}"));
            }
        }
        let suffix = format!(" ({server} MCP Server)");
        if let Some(t) = tool.title.strip_suffix(&suffix) {
            return Some(format!("mcp__{server}__{t}"));
        }
    }
    if allow_kiro_display {
        if let Some(server) = tool.kiro_server.as_deref()
            && servers.iter().any(|s| s == server)
            && let Some(t) = tool.title.strip_prefix(&format!("@{server}/"))
            && !t.is_empty()
            && !t.contains(' ')
        {
            return Some(format!("mcp__{server}__{t}"));
        }
        if is_kiro && tool.kind.as_deref().unwrap_or("other") == "other" {
            for server in servers {
                if let Some(t) = tool.title.strip_prefix(&format!("@{server}/"))
                    && !t.is_empty()
                    && !t.contains(' ')
                {
                    return Some(format!("mcp__{server}__{t}"));
                }
            }
        }
    }
    None
}

fn capitalize(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

/// Canonical tool-call body from the merged ACP state.
fn tool_body(
    tool: &ToolState,
    cwd: &str,
    mcp_servers: &[String],
    allow_kiro_display: bool,
    is_kiro: bool,
) -> ItemBody {
    let kind = tool.kind.as_deref().unwrap_or("other");
    let raw = &tool.raw_input;
    let mut input = match raw {
        Value::Object(m) => m.clone(),
        Value::Null => Map::new(),
        other => {
            let mut m = Map::new();
            m.insert("input".into(), other.clone());
            m
        }
    };
    let raw_str = |keys: &[&str]| {
        keys.iter()
            .find_map(|k| raw.get(*k).and_then(Value::as_str))
            .map(str::to_owned)
    };
    let location = tool
        .locations
        .first()
        .and_then(|l| l.get("path"))
        .and_then(Value::as_str)
        .map(str::to_owned);

    if let Some(full) = mcp_tool_name(tool, mcp_servers, allow_kiro_display, is_kiro) {
        return ItemBody::ToolCall {
            tool: full.clone(),
            tool_kind: ToolKind::Mcp,
            title: full,
            input: Value::Object(input),
            output: None,
            is_error: false,
            images: Vec::new(),
        };
    }
    let name = tool.name.as_deref().unwrap_or_default();
    let mut shown_title = tool.title.clone();
    let (tool_name, tool_kind) = match kind {
        "execute" => ("Shell".to_owned(), ToolKind::Command),
        "edit" | "delete" | "move" => (
            if name.is_empty() {
                capitalize(kind)
            } else {
                capitalize(name)
            },
            ToolKind::FileChange,
        ),
        "read" => ("Read".to_owned(), ToolKind::FileRead),
        "search" => (
            if name.is_empty() {
                "Search".to_owned()
            } else {
                capitalize(name)
            },
            ToolKind::Search,
        ),
        "fetch" => ("WebFetch".to_owned(), ToolKind::WebFetch),
        _ if matches!(name, "todowrite" | "todo_write" | "TodoWrite") => {
            ("TodoWrite".to_owned(), ToolKind::Todo)
        }
        _ if matches!(name, "task" | "Task" | "agent" | "invoke_subagent") => {
            ("Agent".to_owned(), ToolKind::Subagent)
        }
        _ if matches!(name, "ask_question" | "AskUserQuestion") => {
            ("AskUserQuestion".to_owned(), ToolKind::Other)
        }
        _ => (
            if name.is_empty() {
                capitalize(kind)
            } else {
                capitalize(name)
            },
            ToolKind::Other,
        ),
    };
    match tool_kind {
        ToolKind::Command => {
            let command =
                raw_str(&["command", "cmd", "CommandLine", "command_line"]).or_else(|| {
                    raw.get("command").and_then(Value::as_array).map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .collect::<Vec<_>>()
                            .join(" ")
                    })
                });
            if let Some(c) = command {
                input.insert("command".into(), json!(c));
            }
        }
        ToolKind::FileChange | ToolKind::FileRead => {
            let path = location.clone().or_else(|| {
                raw_str(&[
                    "file_path",
                    "filePath",
                    "path",
                    "absolute_path",
                    "Path",
                    "TargetFile",
                ])
            });
            if let Some(p) = path {
                // Antigravity on Windows: `/C:/…`, in the title too.
                let file = loft_config::drop_drive_slash(&p);
                if file != p {
                    shown_title = shown_title.replace(&p, file);
                }
                input.insert("file_path".into(), json!(file));
            }
        }
        _ => {}
    }
    // A bare title ("shell", "glob", "Run invoke_subagent") says nothing: show
    // the real argument.
    let generic = tool.title.is_empty()
        || tool.title.eq_ignore_ascii_case(name)
        || tool.title.eq_ignore_ascii_case(&tool_name)
        || tool.title.eq_ignore_ascii_case(kind)
        || tool
            .title
            .strip_prefix("Run ")
            .is_some_and(|rest| rest.eq_ignore_ascii_case(name));
    // Keep the full command in `input["command"]` when the agent only put it
    // in `title`, so collapsing `title` to one line still lets the user open
    // and inspect the whole command.
    if tool_kind == ToolKind::Command && !generic && !input.contains_key("command") {
        input.insert("command".into(), json!(tool.title.clone()));
    }
    let title = if generic {
        match tool_kind {
            ToolKind::Command => input
                .get("command")
                .and_then(Value::as_str)
                .map(str::to_owned),
            ToolKind::FileChange | ToolKind::FileRead => input
                .get("file_path")
                .and_then(Value::as_str)
                .map(|p| relative(p, cwd)),
            ToolKind::Subagent => raw_str(&[
                "Role",
                "role",
                "description",
                "Prompt",
                "prompt",
                "TypeName",
                "type_name",
            ]),
            _ => raw_str(&[
                "Role",
                "role",
                "pattern",
                "query",
                "url",
                "path",
                "description",
                "prompt",
                "Prompt",
            ])
            .or_else(|| {
                raw.pointer("/questions/0/question")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .or_else(|| {
                // Code-mode tools (OpenCode `execute`): the first line.
                raw_str(&["code"]).and_then(|code| {
                    code.lines()
                        .map(str::trim)
                        .find(|l| !l.is_empty())
                        .map(|l| l.chars().take(100).collect())
                })
            }),
        }
        .unwrap_or_else(|| {
            if tool.title.is_empty() {
                tool_name.clone()
            } else {
                tool.title.clone()
            }
        })
    } else {
        shown_title
    };
    let title = one_line(&title, 200);
    ItemBody::ToolCall {
        tool: tool_name,
        tool_kind,
        title,
        input: Value::Object(input),
        output: None,
        is_error: false,
        images: Vec::new(),
    }
}

fn parse_semver(s: &str) -> Option<(u64, u64, u64)> {
    let core = s.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next().unwrap_or("0").parse().ok()?;
    Some((major, minor, patch))
}

fn is_daemon_tool(tool: &ToolState) -> bool {
    tool.raw_input
        .get("IsDaemon")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

fn background_tool_label(tool: &ToolState) -> String {
    let raw = &tool.raw_input;
    for key in ["toolSummary", "CommandLine", "command", "Prompt", "prompt"] {
        if let Some(v) = raw.get(key).and_then(Value::as_str)
            && !v.trim().is_empty()
        {
            return one_line(v, 120);
        }
    }
    if !tool.title.trim().is_empty() {
        return one_line(&tool.title, 120);
    }
    tool.name
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(|s| one_line(s, 120))
        .unwrap_or_else(|| "a background task".to_owned())
}

fn subagent_label(tool: &ToolState) -> String {
    for key in ["Role", "role", "TypeName", "type_name"] {
        if let Some(v) = tool.raw_input.get(key).and_then(Value::as_str)
            && !v.trim().is_empty()
        {
            return one_line(v, 120);
        }
    }
    "subagent".to_owned()
}

/// Collapse line breaks and excess whitespace into a single-line title.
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

/// The effort levels a session's current model offers (its `thought_level`
/// select, without `default`), in the agent's order; `None` when it has no
/// such option.
pub fn offered_efforts(result: &Value) -> Option<Vec<String>> {
    let opt = result
        .get("configOptions")?
        .as_array()?
        .iter()
        .find(|o| o.get("category").and_then(Value::as_str) == Some("thought_level"))?;
    let Setting::ConfigOption { values, .. } = config_select(opt)? else {
        return None;
    };
    Some(values.into_iter().filter(|v| v != "default").collect())
}

/// `initialize`'s params: what Agentloft is and what it offers the agent.
pub fn initialize_params() -> Value {
    json!({
        "protocolVersion": PROTOCOL_VERSION,
        // The agent uses its own file system and shell tools.
        "clientCapabilities": {
            "fs": { "readTextFile": false, "writeTextFile": false },
            "terminal": false,
            "elicitation": { "form": {} },
        },
        "clientInfo": { "name": "agentloft", "title": "Agentloft", "version": env!("CARGO_PKG_VERSION") },
    })
}

/// The models a session offers: a `configOptions` model select (flat or
/// grouped options) or the legacy `models.availableModels` list.
pub fn offered_models(result: &Value) -> Vec<loft_protocol::ModelInfo> {
    let info = |id: &str, name: Option<&str>, current: Option<&str>| loft_protocol::ModelInfo {
        id: id.to_owned(),
        display_name: name.unwrap_or(id).to_owned(),
        description: None,
        is_default: current == Some(id),
        ..Default::default()
    };
    if let Some(select) = result
        .get("configOptions")
        .and_then(Value::as_array)
        .and_then(|opts| {
            opts.iter().find(|o| {
                o.get("category").and_then(Value::as_str) == Some("model")
                    || o.get("id").and_then(Value::as_str) == Some("model")
            })
        })
    {
        let current = select.get("currentValue").and_then(Value::as_str);
        let mut out = Vec::new();
        for opt in select
            .get("options")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            // Grouped options carry their own `options` list.
            let inner = opt.get("options").and_then(Value::as_array);
            for o in inner
                .map(|v| v.iter().collect::<Vec<_>>())
                .unwrap_or_else(|| vec![opt])
            {
                if let Some(id) = o.get("value").and_then(Value::as_str) {
                    let mut model = info(id, o.get("name").and_then(Value::as_str), current);
                    if let Some(kiro) = o.pointer("/_meta/kiro")
                        && kiro["hasEffort"].as_bool() == Some(true)
                        && let Some(levels) = kiro["effortLevels"].as_array()
                    {
                        model.efforts = levels
                            .iter()
                            .filter_map(Value::as_str)
                            .filter(|level| *level != "default")
                            .map(str::to_owned)
                            .collect();
                        model.default_effort = kiro["defaultEffortLevel"]
                            .as_str()
                            .filter(|level| model.efforts.iter().any(|e| e == *level))
                            .map(str::to_owned);
                    }
                    out.push(model);
                }
            }
        }
        return out;
    }
    let Some(models) = result.get("models") else {
        return Vec::new();
    };
    let current = models.get("currentModelId").and_then(Value::as_str);
    models
        .get("availableModels")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|m| {
            let id = m.get("modelId").and_then(Value::as_str)?;
            Some(info(id, m.get("name").and_then(Value::as_str), current))
        })
        .collect()
}

/// Slash commands advertised in an ACP `available_commands_update` payload.
///
/// When `include_usage` is set (Antigravity), `/usage` is added if the agent
/// didn't list it: Agentloft renders `/usage` as a plan-quota card for it.
/// When `is_kiro` is set, `/compact` and `/context` (wired to Kiro's ACP
/// extension RPCs) are added if not already listed.
pub fn available_commands(
    update: &Value,
    include_usage: bool,
    is_kiro: bool,
) -> Vec<loft_protocol::SlashCommandInfo> {
    let mut commands: Vec<loft_protocol::SlashCommandInfo> = update
        .get("availableCommands")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|c| {
            let name = c
                .get("name")
                .and_then(Value::as_str)?
                .trim()
                .trim_start_matches('/');
            if name.is_empty() {
                return None;
            }
            let description = c
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let argument_hint = c
                .pointer("/input/hint")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let builtin = c
                .get("builtin")
                .and_then(Value::as_bool)
                .unwrap_or_else(|| {
                    c.pointer("/_meta/kiro/type").and_then(Value::as_str) != Some("skill")
                        && c.pointer("/_meta/kiro/resource/resourceType")
                            .and_then(Value::as_str)
                            != Some("skill")
                });
            Some(loft_protocol::SlashCommandInfo {
                name: name.to_owned(),
                description,
                argument_hint,
                builtin,
                insert: String::new(),
            })
        })
        .collect();
    let mut add_builtin = |name: &str, description: &str| {
        if !commands.iter().any(|c| c.name == name) {
            commands.push(loft_protocol::SlashCommandInfo {
                name: name.into(),
                description: description.into(),
                argument_hint: String::new(),
                builtin: true,
                insert: String::new(),
            });
        }
    };
    if include_usage {
        add_builtin("usage", "Show plan usage and quota limits");
    }
    if is_kiro {
        add_builtin(
            "compact",
            "Compact conversation history to reduce context usage",
        );
        add_builtin("context", "Show context window usage breakdown");
    }
    commands
}

/// Translate Kiro's `session_info_update` (`_meta.kiro.breakdown`) into the
/// footer `ContextUse` meter and the `/context` card payload.
fn kiro_context_info(u: &Value) -> Option<(ContextUse, Value)> {
    let kiro = u.pointer("/_meta/kiro")?;
    let breakdown = kiro.get("breakdown").filter(|b| b.is_object())?;
    let tok = |ptr: &str| breakdown.pointer(ptr).and_then(Value::as_u64).unwrap_or(0);
    let ctx_files = tok("/contextFiles/tokens");
    let mcp_tools = tok("/tools/mcp/tokens");
    let tools_total = tok("/tools/tokens");
    let builtin_tools = {
        let b = tok("/tools/builtin/tokens");
        if b == 0 && mcp_tools == 0 {
            tools_total
        } else {
            b
        }
    };
    let memory = tok("/memory/tokens");
    let prompts = tok("/yourPrompts/tokens");
    let responses = tok("/kiroResponses/tokens");
    let session_files = tok("/sessionFiles/tokens");
    let total =
        ctx_files + builtin_tools + mcp_tools + memory + prompts + responses + session_files;
    let pct = kiro
        .get("usagePercentage")
        .or_else(|| kiro.pointer("/contextUsage/usagePercentage"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let max_tokens = if pct > 0.0 && total > 0 {
        ((total as f64) / (pct / 100.0)).round() as u64
    } else {
        total.max(1)
    };
    let mut categories = Vec::new();
    let mut push_cat = |id: &str, name: &str, tokens: u64, kind: &str| {
        if tokens > 0 {
            categories.push(json!({
                "id": id,
                "name": name,
                "tokens": tokens,
                "kind": kind,
            }));
        }
    };
    push_cat("system_tools", "Built-in tools", builtin_tools, "used");
    push_cat("mcp_tools", "MCP tools", mcp_tools, "used");
    push_cat(
        "memory_files",
        "Context & memory",
        ctx_files + memory + session_files,
        "used",
    );
    push_cat("messages", "Messages", prompts + responses, "used");
    push_cat(
        "free",
        "Free space",
        max_tokens.saturating_sub(total),
        "free",
    );

    let mut memory_files = Vec::new();
    for (ptr, kind_label) in [
        ("/contextFiles/items", "context"),
        ("/sessionFiles/items", "session"),
    ] {
        for item in breakdown
            .pointer(ptr)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let name = item.get("name").and_then(Value::as_str).unwrap_or("file");
            let path = item
                .get("uri")
                .and_then(Value::as_str)
                .and_then(|u| u.strip_prefix("file://"))
                .map(loft_config::drop_drive_slash)
                .unwrap_or(name);
            let tokens = item.get("tokens").and_then(Value::as_u64).unwrap_or(0);
            memory_files.push(json!({
                "name": name,
                "path": path,
                "tokens": tokens,
                "type": kind_label,
            }));
        }
    }

    let threshold_pct = kiro
        .get("summarizationThreshold")
        .or_else(|| kiro.pointer("/contextUsage/summarizationThreshold"))
        .and_then(Value::as_f64);
    let mut info = json!({
        "totalTokens": total,
        "maxTokens": max_tokens,
        "percentage": pct.round(),
        "categories": categories,
        "memoryFiles": memory_files,
    });
    if prompts + responses > 0 {
        info["messageBreakdown"] = json!({
            "userMessageTokens": prompts,
            "assistantMessageTokens": responses,
        });
    }
    if let Some(tp) = threshold_pct.filter(|p| *p > 0.0) {
        info["isAutoCompactEnabled"] = json!(true);
        info["autoCompactThreshold"] = json!(((max_tokens as f64) * (tp / 100.0)).round() as u64);
    }
    let window = (pct > 0.0 && total > 0).then_some(max_tokens);
    Some((
        ContextUse {
            tokens: total,
            window,
        },
        info,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = include_str!("../fixtures/opencode-2.2.5-turn.jsonl");

    #[test]
    fn usage_updates_say_how_full_the_context_is() {
        let mut t = ready();
        let out = t.on_line(&update(json!({
            "sessionUpdate": "usage_update", "used": 7195, "size": 262144,
            "cost": {"amount": 0, "currency": "USD"}
        })));
        assert!(matches!(
            events(&out)[..],
            [HarnessEvent::ContextUsed(ContextUse {
                tokens: 7195,
                window: Some(262_144)
            })]
        ));
    }

    fn events(out: &[Out]) -> Vec<&HarnessEvent> {
        out.iter()
            .filter_map(|o| match o {
                Out::Event(e) => Some(e),
                _ => None,
            })
            .collect()
    }

    fn sends(out: &[Out]) -> Vec<&Value> {
        out.iter()
            .filter_map(|o| match o {
                Out::Send(v) => Some(v),
                _ => None,
            })
            .collect()
    }

    fn agentloft_mcp() -> McpServer {
        McpServer {
            name: "agentloft".into(),
            command: "/Apps/Agentloft/agentloftd".into(),
            args: vec!["mcp".into(), "--thread".into(), "T".into()],
        }
    }

    fn translator(resume: Option<&str>) -> Translator {
        Translator::new(
            "OpenCode",
            "/tmp/probe".into(),
            None,
            None,
            resume.map(str::to_owned),
            vec![],
        )
    }

    /// A translator with an open session `S` (no model/mode selectors).
    fn ready() -> Translator {
        let mut t = translator(None);
        t.initialize();
        t.on_line(
            r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentCapabilities":{}}}"#,
        );
        t.on_line(r#"{"jsonrpc":"2.0","id":2,"result":{"sessionId":"S"}}"#);
        t
    }

    fn update(u: Value) -> String {
        json!({ "jsonrpc": "2.0", "method": "session/update",
                "params": { "sessionId": "S", "update": u } })
        .to_string()
    }

    #[test]
    fn antigravity_steering_finishes_with_the_latest_prompt() {
        let mut t = ready();
        t.start_turn("original");
        for (id, text) in [(4, "steered"), (5, "steered twice")] {
            let out = t.steer_with(text, Vec::new());
            assert!(events(&out).is_empty());
            assert_eq!(
                sends(&out)[0],
                &json!({
                    "jsonrpc": "2.0", "id": id, "method": "session/prompt",
                    "params": {"sessionId":"S", "prompt":[{"type":"text","text":text}]}
                })
            );
        }
        let fixture = include_str!("../fixtures/antigravity-1.5.14-steering.jsonl");
        let mut lines = fixture.lines();
        assert!(t.on_line(lines.next().unwrap()).is_empty());
        assert!(t.on_line(lines.next().unwrap()).is_empty());
        let out: Vec<_> = lines.flat_map(|line| t.on_line(line)).collect();
        assert!(events(&out).iter().any(|event| matches!(
                event, HarnessEvent::ItemDelta { text, .. } if text.contains("STEERED_TWICE")
        )));
        let done: Vec<_> = events(&out)
            .into_iter()
            .filter(|event| matches!(event, HarnessEvent::TurnCompleted { .. }))
            .collect();
        assert!(matches!(done.as_slice(), [HarnessEvent::TurnCompleted {
            status: TurnStatus::Completed, usage: Some(usage), ..
        }] if usage.input_tokens == 13_570 && usage.output_tokens == 1_667));
    }

    #[test]
    fn steering_joins_a_prompt_that_has_not_been_sent() {
        let mut t = Translator::new("Antigravity", "/tmp/probe".into(), None, None, None, vec![]);
        t.initialize();
        t.start_turn("first message");
        assert!(t.steer_with("second message", Vec::new()).is_empty());
        t.on_line(
            r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentCapabilities":{}}}"#,
        );
        let out = t.on_line(r#"{"jsonrpc":"2.0","id":2,"result":{"sessionId":"S"}}"#);
        assert_eq!(
            sends(&out)[0]["params"]["prompt"][0]["text"],
            "first message\n\nsecond message"
        );
    }

    fn permission(id: u64, tool_call: Value) -> String {
        json!({ "jsonrpc": "2.0", "id": id, "method": "session/request_permission",
                "params": { "sessionId": "S", "toolCall": tool_call, "options": [
                    { "optionId": "once", "kind": "allow_once", "name": "Allow once" },
                    { "optionId": "always", "kind": "allow_always", "name": "Always allow" },
                    { "optionId": "reject", "kind": "reject_once", "name": "Reject" },
                ] } })
        .to_string()
    }

    #[test]
    fn offered_models_from_config_options_and_legacy_state() {
        let line = FIXTURE.lines().nth(1).unwrap();
        let v: Value = serde_json::from_str(line).unwrap();
        let models = offered_models(&v["result"]);
        assert!(models.len() >= 4, "{models:?}");
        let default: Vec<_> = models.iter().filter(|m| m.is_default).collect();
        assert_eq!(default.len(), 1);
        assert_eq!(default[0].id, "opencode/iceman-free");
        let legacy = json!({"models": {"currentModelId": "b", "availableModels": [
            {"modelId": "a", "name": "Model A"}, {"modelId": "b", "name": "Model B"}]}});
        let models = offered_models(&legacy);
        assert_eq!(models[1].display_name, "Model B");
        assert!(models[1].is_default && !models[0].is_default);
    }

    #[test]
    fn images_go_as_content_blocks_only_when_supported() {
        let image = || vec![("image/png".to_owned(), "iVBOR".to_owned())];
        // No `promptCapabilities.image`: text only, plus a notice.
        let mut t = ready();
        let out = t.start_turn_with("look", image());
        assert!(matches!(events(&out)[1], HarnessEvent::Notice { .. }));
        assert_eq!(
            sends(&out)[0]["params"]["prompt"].as_array().unwrap().len(),
            1
        );
        // Advertised: an image block after the text.
        let mut t = translator(None);
        t.initialize();
        t.on_line(r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentCapabilities":{"promptCapabilities":{"image":true}}}}"#);
        t.on_line(r#"{"jsonrpc":"2.0","id":2,"result":{"sessionId":"S"}}"#);
        let out = t.start_turn_with("look", image());
        let prompt = &sends(&out)[0]["params"]["prompt"];
        assert_eq!(
            prompt[1],
            json!({"type": "image", "mimeType": "image/png", "data": "iVBOR"})
        );
    }

    #[test]
    fn handshake_then_session_then_queued_prompt() {
        let mut t = Translator::new(
            "OpenCode",
            "/tmp/probe".into(),
            None,
            None,
            None,
            vec![agentloft_mcp()],
        );
        let init = t.initialize();
        assert_eq!(init["jsonrpc"], "2.0");
        assert_eq!(init["method"], "initialize");
        assert_eq!(init["params"]["protocolVersion"], 1);
        assert_eq!(
            init["params"]["clientCapabilities"]["fs"]["readTextFile"],
            false
        );
        assert_eq!(init["params"]["clientCapabilities"]["terminal"], false);
        // The prompt arrives before the session exists → queued.
        let out = t.start_turn("hi");
        assert!(matches!(events(&out)[..], [HarnessEvent::TurnStarted]));
        assert!(sends(&out).is_empty());

        let mut lines = FIXTURE.lines();
        let out = t.on_line(lines.next().unwrap());
        let new = sends(&out)[0];
        assert_eq!(new["method"], "session/new");
        assert_eq!(new["params"]["cwd"], "/tmp/probe");
        assert_eq!(
            new["params"]["mcpServers"][0],
            json!({ "name": "agentloft", "command": "/Apps/Agentloft/agentloftd",
                    "args": ["mcp", "--thread", "T"], "env": [] })
        );
        let out = t.on_line(lines.next().unwrap());
        let HarnessEvent::SessionReady {
            native_session_id,
            model,
            ..
        } = events(&out)[0]
        else {
            panic!("{out:?}")
        };
        assert_eq!(native_session_id, "ses_e40b386d1ffeSL1Vzm3xwq9E25");
        assert_eq!(model.as_deref(), Some("opencode/iceman-free"));
        let prompt = sends(&out)[0];
        assert_eq!(prompt["method"], "session/prompt");
        assert_eq!(prompt["id"], 3);
        assert_eq!(prompt["params"]["sessionId"], *native_session_id);
        assert_eq!(prompt["params"]["prompt"][0]["text"], "hi");
    }

    #[test]
    fn recorded_turn_replays_with_permissions() {
        let mut t = translator(None);
        t.initialize();
        let mut out = t.start_turn("x");
        let mut approvals = Vec::new();
        for line in FIXTURE.lines() {
            let produced = t.on_line(line);
            for o in &produced {
                if let Out::Event(HarnessEvent::RequestOpened {
                    native_id,
                    kind,
                    title,
                    detail,
                    options,
                    related_item,
                }) = o
                {
                    approvals.push((*kind, title.clone(), detail.clone()));
                    assert_eq!(
                        options,
                        &vec![
                            DecisionKind::AllowOnce,
                            DecisionKind::AllowSession,
                            DecisionKind::Deny,
                            DecisionKind::DenyAndStop
                        ]
                    );
                    assert!(related_item.is_some());
                    let reply = t.respond(native_id, DecisionKind::AllowOnce);
                    let v = sends(&reply)[0];
                    assert_eq!(v["id"].to_string(), *native_id, "echoes the agent's id");
                    assert_eq!(
                        v["result"],
                        json!({ "outcome": { "outcome": "selected", "optionId": "once" } })
                    );
                    out.extend(reply);
                }
            }
            out.extend(produced);
        }
        assert_eq!(approvals.len(), 2);
        assert_eq!(approvals[0].0, RequestKind::ToolApproval);
        assert_eq!(approvals[0].1, "Shell: touch acp-live.txt");
        assert_eq!(approvals[0].2["input"]["command"], "touch acp-live.txt");
        assert_eq!(approvals[1].0, RequestKind::FileChangeApproval);
        assert_eq!(approvals[1].1, "Edit: a.txt");
        assert!(
            approvals[1].2["diff"]
                .as_str()
                .unwrap()
                .contains("-hello\n+world")
        );

        let evs = events(&out);
        // Pending calls are shown once their real input is known.
        let started: Vec<(&str, ToolKind, &str)> = evs
            .iter()
            .filter_map(|e| match e {
                HarnessEvent::ItemStarted {
                    body:
                        ItemBody::ToolCall {
                            tool,
                            tool_kind,
                            title,
                            ..
                        },
                    ..
                } => Some((tool.as_str(), *tool_kind, title.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(
            started,
            vec![
                ("Shell", ToolKind::Command, "touch acp-live.txt"),
                ("Read", ToolKind::FileRead, "a.txt"),
                ("Edit", ToolKind::FileChange, "a.txt"),
            ]
        );
        let completed: Vec<(&ItemStatus, &str)> = evs
            .iter()
            .filter_map(|e| match e {
                HarnessEvent::ItemCompleted {
                    status,
                    tool_result: Some(r),
                    ..
                } => Some((status, r.output.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(completed.len(), 3);
        assert!(completed.iter().all(|(s, _)| **s == ItemStatus::Completed));
        assert!(completed.iter().any(|(_, o)| *o == "(no output)"));
        let edit = completed
            .iter()
            .find(|(_, o)| o.starts_with("Edited a.txt"))
            .unwrap();
        assert!(
            edit.1
                .contains("--- a/a.txt\n+++ b/a.txt\n@@ -1,1 +1,1 @@\n-hello\n+world")
        );
        let text = |channel: DeltaChannel| -> String {
            evs.iter()
                .filter_map(|e| match e {
                    HarnessEvent::ItemDelta {
                        channel: c, text, ..
                    } if *c == channel => Some(text.as_str()),
                    _ => None,
                })
                .collect()
        };
        assert_eq!(text(DeltaChannel::Text), "done");
        assert!(!text(DeltaChannel::Reasoning).is_empty());
        // Every started item is completed before the turn ends.
        let started_ids: Vec<&String> = evs
            .iter()
            .filter_map(|e| match e {
                HarnessEvent::ItemStarted { native_id, .. } => Some(native_id),
                _ => None,
            })
            .collect();
        for id in started_ids {
            assert!(
                evs.iter().any(|e| matches!(e, HarnessEvent::ItemCompleted { native_id, .. } if native_id == id)),
                "{id} never completed"
            );
        }
        match evs.last().unwrap() {
            HarnessEvent::TurnCompleted {
                status,
                usage,
                error,
            } => {
                assert_eq!(*status, TurnStatus::Completed);
                assert!(error.is_none());
                let u = usage.as_ref().expect("usage");
                assert_eq!(
                    (u.input_tokens, u.output_tokens, u.cache_read_tokens),
                    (7813, 74, 13312)
                );
                assert_eq!(u.cost_usd, Some(0.0));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn kiro_streams_a_turn_with_models_and_approval() {
        let mut t = Translator::new("Kiro", "/tmp/probe".into(), None, None, None, vec![]);
        t.initialize();
        t.start_turn("Run /bin/pwd, then say ACP ready.");
        let fixture = include_str!("../fixtures/kiro-3.6.0-turn.jsonl");
        let mut lines = fixture.lines();
        let init = t.on_line(lines.next().unwrap());
        assert_eq!(sends(&init)[0]["method"], "session/new");
        let ready = t.on_line(lines.next().unwrap());
        assert!(matches!(
            events(&ready)[0],
            HarnessEvent::SessionReady { models, model: Some(model), .. }
                if model == "auto" && models.iter().any(|m| m.id == "claude-haiku-4.5")
        ));
        assert_eq!(sends(&ready)[0]["method"], "session/prompt");

        t.on_line(lines.next().unwrap()); // pending tool call
        let approval = t.on_line(lines.next().unwrap());
        let request = events(&approval).into_iter().find_map(|e| match e {
            HarnessEvent::RequestOpened {
                native_id,
                title,
                options,
                ..
            } if title == "Shell: /bin/pwd" && options.contains(&DecisionKind::AllowOnce) => {
                Some(native_id)
            }
            _ => None,
        });
        let reply = t.respond(request.expect("shell approval"), DecisionKind::AllowOnce);
        assert_eq!(sends(&reply)[0]["result"]["outcome"]["optionId"], "accept");
        let out: Vec<_> = lines.flat_map(|line| t.on_line(line)).collect();
        assert!(events(&out).iter().any(|event| matches!(
            event, HarnessEvent::ItemDelta { text, .. } if text == "ACP ready."
        )));
        assert!(matches!(
            events(&out).last(),
            Some(HarnessEvent::TurnCompleted {
                status: TurnStatus::Completed,
                ..
            })
        ));
    }

    #[test]
    fn kiro_waits_for_late_model_options_before_sending_a_prompt() {
        let mut t = Translator::new(
            "Kiro",
            "/tmp/probe".into(),
            Some("claude-haiku-4.5".into()),
            None,
            None,
            vec![],
        );
        t.is_kiro = true;
        t.initialize();
        t.start_turn("Hello");
        let fixture = include_str!("../fixtures/kiro-3.6.0-turn.jsonl");
        let mut lines = fixture.lines();
        t.on_line(lines.next().unwrap());
        let mut opened: Value = serde_json::from_str(lines.next().unwrap()).unwrap();
        let options = opened["result"]["configOptions"].take();
        assert!(t.on_value(&opened).is_empty());
        assert!(t.awaiting_models);

        let out = t.on_line(&update(json!({
            "sessionUpdate": "config_option_update",
            "configOptions": options
        })));
        assert!(!t.awaiting_models);
        assert_eq!(sends(&out).len(), 1);
        assert_eq!(sends(&out)[0]["method"], "session/set_config_option");
        assert_eq!(sends(&out)[0]["params"]["value"], "claude-haiku-4.5");
        let out = t.on_line(r#"{"jsonrpc":"2.0","id":3,"result":{}}"#);
        assert_eq!(sends(&out)[0]["method"], "session/prompt");
    }

    #[test]
    fn kiro_mcp_identity_connects_approval_and_tool_result() {
        let fixture = include_str!("../fixtures/kiro-3.6.0-mcp.jsonl");
        let mut lines = fixture.lines();
        let call = lines.next().unwrap();
        let request: Value = serde_json::from_str(lines.next().unwrap()).unwrap();
        let start = || {
            let mut t = ready();
            t.mcp_servers = vec![agentloft_mcp()];
            t.auto_allow_mcp = vec!["agentloft".into()];
            t.start_turn("List threads");
            t.on_line(call);
            t
        };
        let mut unverified = request.clone();
        unverified["params"]
            .as_object_mut()
            .unwrap()
            .remove("_meta");
        let out = start().on_value(&unverified);
        assert!(
            events(&out)
                .iter()
                .any(|event| matches!(event, HarnessEvent::RequestOpened { .. }))
        );

        let mut t = start();
        let out = t.on_value(&request);
        assert!(events(&out).is_empty());
        assert_eq!(
            sends(&out)[0]["result"]["outcome"],
            json!({"outcome": "selected", "optionId": "accept"})
        );
        let out = t.on_line(lines.next().unwrap());
        assert!(events(&out).iter().any(|event| matches!(
            event,
            HarnessEvent::ItemStarted {
                body: ItemBody::ToolCall { tool, tool_kind: ToolKind::Mcp, .. }, ..
            } if tool == "mcp__agentloft__list_threads"
        )));
        assert!(events(&out).iter().any(|event| matches!(
            event,
            HarnessEvent::ItemCompleted {
                status: ItemStatus::Completed,
                ..
            }
        )));
    }

    #[test]
    fn kiro_mcp_without_permission_request_normalizes_tool_name() {
        // In Full Access (`allow-all`) or when already allowed, Kiro skips
        // `session/request_permission` and only sends `tool_call` +
        // `tool_call_update` with `@<server>/<tool>` and `_meta.kiro.serverName`.
        let mut t = ready();
        t.is_kiro = true;
        t.mcp_servers = vec![agentloft_mcp()];
        t.start_turn("Spawn threads");
        let out = t.on_line(&update(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "spawn-1",
            "title": "@agentloft/spawn_thread",
            "kind": "other",
            "status": "pending",
            "rawInput": {"title": "Child", "prompt": "hi"},
            "_meta": {"kiro": {"serverName": "agentloft", "toolOrigin": "default"}}
        })));
        assert!(events(&out).is_empty());
        let out = t.on_line(&update(json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "spawn-1",
            "status": "completed",
            "title": "@agentloft/spawn_thread",
            "rawInput": {"title": "Child", "prompt": "hi"},
            "content": [{"type": "content", "content": {"type": "text", "text": "{\"thread_id\":\"t2\"}"}}],
            "_meta": {"kiro": {"serverName": "agentloft", "toolOrigin": "default"}}
        })));
        assert!(events(&out).iter().any(|event| matches!(
            event,
            HarnessEvent::ItemStarted {
                body: ItemBody::ToolCall { tool, tool_kind: ToolKind::Mcp, .. }, ..
            } if tool == "mcp__agentloft__spawn_thread"
        )));
        assert!(events(&out).iter().any(|event| matches!(
            event,
            HarnessEvent::ItemCompleted {
                body: Some(ItemBody::ToolCall { tool, tool_kind: ToolKind::Mcp, .. }),
                status: ItemStatus::Completed,
                ..
            } if tool == "mcp__agentloft__spawn_thread"
        )));
    }

    #[test]
    fn load_suppresses_history_replay() {
        let mut t = translator(Some("ses_old"));
        t.initialize();
        let out =
            t.on_line(r#"{"jsonrpc":"2.0","id":1,"result":{"agentCapabilities":{"loadSession":true,"sessionCapabilities":{"resume":{}}}}}"#);
        let load = sends(&out)[0];
        assert_eq!(load["method"], "session/load");
        assert_eq!(load["params"]["sessionId"], "ses_old");
        assert_eq!(load["params"]["mcpServers"], json!([]));
        // History replay before the response is not re-emitted.
        for u in [
            json!({"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"old"}}),
            json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"old"}}),
            json!({"sessionUpdate":"tool_call","toolCallId":"t0","title":"x","kind":"execute","status":"completed"}),
        ] {
            let line = json!({"jsonrpc":"2.0","method":"session/update",
                              "params":{"sessionId":"ses_old","update":u}})
            .to_string();
            assert!(t.on_line(&line).is_empty());
        }
        let out = t.on_line(r#"{"jsonrpc":"2.0","id":2,"result":{}}"#);
        assert!(matches!(
            events(&out)[0],
            HarnessEvent::SessionReady { native_session_id, .. } if native_session_id == "ses_old"
        ));
        // Live updates flow again.
        let out = t.on_line(
            &json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"ses_old",
                    "update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"new"}}}})
            .to_string(),
        );
        assert_eq!(events(&out).len(), 2);
    }

    #[test]
    fn resume_falls_back_to_resume_or_new() {
        // Only `sessionCapabilities.resume`.
        let mut t = translator(Some("ses_old"));
        t.initialize();
        let out = t.on_line(
            r#"{"jsonrpc":"2.0","id":1,"result":{"agentCapabilities":{"sessionCapabilities":{"resume":{}}}}}"#,
        );
        assert_eq!(sends(&out)[0]["method"], "session/resume");
        // A lost session: notice, then a fresh one.
        let out = t.on_line(
            r#"{"jsonrpc":"2.0","id":2,"error":{"code":-32002,"message":"Resource not found"}}"#,
        );
        assert!(matches!(
            events(&out)[0],
            HarnessEvent::Notice {
                level: NoticeLevel::Warning,
                ..
            }
        ));
        assert_eq!(sends(&out)[0]["method"], "session/new");

        // Neither: a new session straight away.
        let mut t = translator(Some("ses_old"));
        t.initialize();
        let out = t.on_line(r#"{"jsonrpc":"2.0","id":1,"result":{"agentCapabilities":{}}}"#);
        assert!(matches!(events(&out)[0], HarnessEvent::Notice { .. }));
        assert_eq!(sends(&out)[0]["method"], "session/new");
    }

    #[test]
    fn cancel_answers_open_permissions() {
        let mut t = ready();
        let out = t.start_turn("go");
        assert_eq!(sends(&out)[0]["method"], "session/prompt");
        let out = t.on_line(&permission(
            0,
            json!({"toolCallId":"c1","name":"shell","title":"sleep 30","kind":"execute",
                   "status":"pending","rawInput":{"command":"sleep 30"}}),
        ));
        assert!(
            matches!(events(&out)[..], [HarnessEvent::ItemStarted { .. }, HarnessEvent::RequestOpened { native_id, .. }] if native_id == "0")
        );
        let out = t.interrupt();
        let s = sends(&out);
        assert_eq!(s[0]["method"], "session/cancel");
        assert!(s[0].get("id").is_none(), "a notification");
        assert_eq!(s[0]["params"]["sessionId"], "S");
        assert_eq!(s[1]["id"], 0);
        assert_eq!(s[1]["result"]["outcome"]["outcome"], "cancelled");
        assert!(
            matches!(events(&out)[0], HarnessEvent::RequestResolved { native_id } if native_id == "0")
        );
        t.on_line(&update(
            json!({"sessionUpdate":"tool_call_update","toolCallId":"c1","status":"failed"}),
        ));
        let out = t.on_line(r#"{"jsonrpc":"2.0","id":3,"result":{"stopReason":"cancelled"}}"#);
        assert!(matches!(
            events(&out).last().unwrap(),
            HarnessEvent::TurnCompleted {
                status: TurnStatus::Interrupted,
                ..
            }
        ));
    }

    #[test]
    fn deny_and_stop_rejects_then_cancels() {
        let mut t = ready();
        t.start_turn("go");
        t.on_line(&permission(
            7,
            json!({"toolCallId":"c1","title":"rm -rf x","kind":"execute","rawInput":{"command":"rm -rf x"}}),
        ));
        let out = t.respond("7", DecisionKind::DenyAndStop);
        let s = sends(&out);
        assert_eq!(s[0]["id"], 7);
        assert_eq!(
            s[0]["result"]["outcome"],
            json!({"outcome":"selected","optionId":"reject"})
        );
        assert_eq!(s[1]["method"], "session/cancel");
        // A plain deny keeps the turn going.
        t.on_line(&permission(
            8,
            json!({"toolCallId":"c2","title":"ls","kind":"execute"}),
        ));
        let out = t.respond("8", DecisionKind::Deny);
        assert_eq!(sends(&out).len(), 1);
    }

    #[test]
    fn stop_reasons_map_to_turn_status() {
        for (reason, expect, has_error) in [
            ("end_turn", TurnStatus::Completed, false),
            ("cancelled", TurnStatus::Interrupted, false),
            ("refusal", TurnStatus::Failed, true),
            ("max_tokens", TurnStatus::Failed, true),
            ("max_turn_requests", TurnStatus::Failed, true),
            ("something_new", TurnStatus::Completed, false),
        ] {
            let mut t = ready();
            t.start_turn("go");
            let out = t.on_line(
                &json!({"jsonrpc":"2.0","id":3,"result":{"stopReason":reason}}).to_string(),
            );
            let HarnessEvent::TurnCompleted { status, error, .. } = events(&out).last().unwrap()
            else {
                panic!()
            };
            assert_eq!((*status, error.is_some()), (expect, has_error), "{reason}");
        }
        // A JSON-RPC error fails the turn.
        let mut t = ready();
        t.start_turn("go");
        let out = t.on_line(r#"{"jsonrpc":"2.0","id":3,"error":{"code":-32603,"message":"boom"}}"#);
        assert!(matches!(
            events(&out).last().unwrap(),
            HarnessEvent::TurnCompleted { status: TurnStatus::Failed, error: Some(e), .. } if e == "OpenCode: boom"
        ));
    }

    #[test]
    fn mcp_tools_of_allowed_servers_are_auto_approved() {
        let mut t = Translator::new(
            "OpenCode",
            "/tmp/probe".into(),
            None,
            None,
            None,
            vec![agentloft_mcp()],
        );
        t.auto_allow_mcp = vec!["agentloft".into()];
        t.initialize();
        t.on_line(r#"{"jsonrpc":"2.0","id":1,"result":{"agentCapabilities":{}}}"#);
        t.on_line(r#"{"jsonrpc":"2.0","id":2,"result":{"sessionId":"S"}}"#);
        t.start_turn("go");
        // OpenCode `server_tool`, Claude-style `mcp__server__tool`, Antigravity
        // `mcp_server_tool`, Gemini's display title.
        for (i, call) in [
            json!({"toolCallId":"m1","name":"agentloft_list_threads","title":"agentloft_list_threads","kind":"other"}),
            json!({"toolCallId":"m2","title":"mcp__agentloft__read_thread","kind":"other"}),
            json!({"toolCallId":"m3","title":"browser_open (agentloft MCP Server)","kind":"other"}),
            json!({"toolCallId":"m4","name":"mcp_agentloft_spawn_thread","title":"Run mcp_agentloft_spawn_thread","kind":"other"}),
        ]
        .into_iter()
        .enumerate()
        {
            let out = t.on_line(&permission(i as u64, call));
            assert!(events(&out).is_empty(), "{out:?}");
            assert_eq!(
                sends(&out)[0]["result"]["outcome"],
                json!({"outcome":"selected","optionId":"once"})
            );
        }
        // Another server's tools still ask.
        let out = t.on_line(&permission(
            9,
            json!({"toolCallId":"g1","title":"mcp__github__create_issue","kind":"other","rawInput":{"title":"x"}}),
        ));
        let evs = events(&out);
        let HarnessEvent::RequestOpened { title, .. } = evs.last().unwrap() else {
            panic!("{out:?}")
        };
        assert_eq!(title, "MCP: github · create_issue");
        // Auto-approved calls still render as MCP tool items.
        let out = t.on_line(&update(json!({"sessionUpdate":"tool_call_update","toolCallId":"m1",
            "status":"completed","content":[{"type":"content","content":{"type":"text","text":"[]"}}]})));
        let HarnessEvent::ItemStarted {
            body: ItemBody::ToolCall {
                tool, tool_kind, ..
            },
            ..
        } = events(&out)[0]
        else {
            panic!("{out:?}")
        };
        assert_eq!(
            (tool.as_str(), *tool_kind),
            ("mcp__agentloft__list_threads", ToolKind::Mcp)
        );
    }

    #[test]
    fn model_and_mode_follow_config_options() {
        let mut t = Translator::new(
            "OpenCode",
            "/tmp/probe".into(),
            Some("claude-opus-5-5".into()),
            Some(PermissionMode::ReadOnly),
            None,
            vec![],
        );
        t.initialize();
        t.start_turn("go");
        let mut lines = FIXTURE.lines();
        t.on_line(lines.next().unwrap());
        let out = t.on_line(lines.next().unwrap());
        let s = sends(&out);
        assert_eq!(s.len(), 2, "prompt waits for the settings: {s:?}");
        assert_eq!(s[0]["method"], "session/set_config_option");
        assert_eq!(s[0]["params"]["configId"], "model");
        assert_eq!(s[0]["params"]["value"], "anthropic/claude-opus-5-5");
        assert_eq!(s[1]["params"]["configId"], "mode");
        assert_eq!(s[1]["params"]["value"], "plan");
        assert!(sends(&t.on_line(r#"{"jsonrpc":"2.0","id":3,"result":{}}"#)).is_empty());
        let out = t.on_line(r#"{"jsonrpc":"2.0","id":4,"result":{}}"#);
        assert_eq!(sends(&out)[0]["method"], "session/prompt");
        // OpenCode only has build/plan: full access falls back to build.
        let out = t.set_permission_mode(Some(PermissionMode::FullAccess));
        assert_eq!(sends(&out)[0]["params"]["value"], "build");
        // Harness default leaves the agent alone.
        assert!(t.set_permission_mode(None).is_empty());
        // An unknown model is reported, not sent.
        let out = t.set_model(Some("gpt-nope".into()));
        assert!(sends(&out).is_empty());
        assert!(matches!(events(&out)[0], HarnessEvent::Notice { .. }));
    }

    #[test]
    fn kiro_full_access_is_attached_to_new_and_loaded_sessions() {
        for (resume, method) in [(None, "session/new"), (Some("S"), "session/load")] {
            for mode in [PermissionMode::AskAll, PermissionMode::FullAccess] {
                let mut t = Translator::new(
                    "Kiro",
                    "/tmp/probe".into(),
                    None,
                    Some(mode),
                    resume.map(str::to_owned),
                    vec![],
                );
                t.is_kiro = true;
                t.initialize();
                let out = t.on_line(
                    include_str!("../fixtures/kiro-3.6.0-turn.jsonl")
                        .lines()
                        .next()
                        .unwrap(),
                );
                let req = sends(&out)[0];
                assert_eq!(req["method"], method);
                assert_eq!(req["params"]["sessionId"].as_str(), resume);
                let preset = req.pointer("/params/_meta/kiro/policyPreset");
                if mode == PermissionMode::FullAccess {
                    assert_eq!(preset, Some(&json!(["allow-all"])));
                } else {
                    assert!(preset.is_none());
                }
            }
        }
    }

    #[test]
    fn kiro_discovers_effort_from_auto_and_applies_it_after_a_model_switch() {
        let mut t = Translator::new("Kiro", "/tmp/probe".into(), None, None, None, vec![]);
        t.is_kiro = true;
        t.initialize();
        t.on_line(
            include_str!("../fixtures/kiro-3.6.0-turn.jsonl")
                .lines()
                .next()
                .unwrap(),
        );
        // Like Kiro V3, the model list names all available levels while the
        // `thought_level` option only appears on a model that supports them.
        let model = |current: &str| {
            json!({
                "type": "select", "id": "model", "category": "model", "currentValue": current,
                "options": [{"value": "auto", "name": "Auto", "_meta": {"kiro": {"hasEffort": false}}},
                            {"value": "claude-opus-4.8", "name": "Opus", "_meta": {"kiro": {
                                "hasEffort": true, "effortLevels": ["low", "medium", "high", "max"],
                                "defaultEffortLevel": "medium"
                            }}}]
            })
        };
        let effort = |current: &str| {
            json!({
                "type": "select", "id": "effortLevel", "category": "thought_level", "currentValue": current,
                "options": [{"value": "low"}, {"value": "medium"}, {"value": "high"}, {"value": "max"}]
            })
        };
        let reply = |id, result| json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string();
        let out = t.on_line(&reply(
            2,
            json!({"sessionId": "S", "configOptions": [model("auto")]}),
        ));
        let HarnessEvent::SessionReady { models, .. } = events(&out)[0] else {
            panic!("{out:?}");
        };
        assert!(models[0].efforts.is_empty());
        assert_eq!(models[1].efforts, ["low", "medium", "high", "max"]);
        assert_eq!(models[1].default_effort.as_deref(), Some("medium"));

        assert_eq!(
            sends(&t.set_model(Some("claude-opus-4.8".into())))[0]["params"]["configId"],
            "model"
        );
        assert!(t.set_effort(Some("max".into())).is_empty());
        assert!(sends(&t.start_turn("go")).is_empty());
        let opus = |current| json!({"configOptions": [model("claude-opus-4.8"), effort(current)]});
        let out = t.on_line(&reply(3, opus("medium")));
        assert_eq!(
            sends(&out)[0]["params"],
            json!({"sessionId": "S", "configId": "effortLevel", "value": "max"})
        );
        let out = t.on_line(&reply(4, opus("max")));
        assert_eq!(sends(&out)[0]["method"], "session/prompt");
        let out = t.set_effort(None);
        assert_eq!(sends(&out)[0]["params"]["value"], "medium");
        t.on_line(&reply(6, opus("medium")));
        t.set_model(Some("auto".into()));
        t.on_line(&reply(7, json!({"configOptions": [model("auto")]})));
        let out = t.set_effort(Some("max".into()));
        assert!(sends(&out).is_empty());
        assert!(matches!(events(&out)[0], HarnessEvent::Notice { .. }));
    }

    /// OpenCode 2.3.0: `effort` (`thought_level`) whose values depend on
    /// the model and reset to `default` when the model changes.
    #[test]
    fn effort_follows_the_model() {
        let options = |model: &str, effort: &str, efforts: &[&str]| {
            json!([
                { "id": "model", "category": "model", "type": "select", "currentValue": model,
                  "options": [{ "value": "opencode/free", "name": "Free" },
                              { "value": "anthropic/claude-opus-5-5", "name": "Opus" }] },
                { "id": "effort", "category": "thought_level", "type": "select", "currentValue": effort,
                  "options": efforts.iter().map(|e| json!({ "value": e, "name": e })).collect::<Vec<_>>() },
            ])
        };
        let opus = ["low", "medium", "high", "xhigh", "max", "default"];
        let mut t = Translator::new(
            "OpenCode",
            "/tmp/probe".into(),
            Some("anthropic/claude-opus-5-5".into()),
            None,
            None,
            vec![],
        );
        t.effort = Some("max".into());
        t.initialize();
        t.on_line(r#"{"jsonrpc":"2.0","id":1,"result":{"agentCapabilities":{}}}"#);
        let session = json!({ "sessionId": "S",
            "configOptions": options("opencode/free", "default", &["none", "high", "default"]) });
        assert_eq!(
            offered_efforts(&session),
            Some(vec!["none".to_owned(), "high".to_owned()])
        );
        let out = t.on_line(&json!({ "jsonrpc": "2.0", "id": 2, "result": session }).to_string());
        // The free model has no `max`: only the model is switched for now.
        let s = sends(&out);
        assert_eq!(s.len(), 1, "{s:?}");
        assert_eq!(s[0]["params"]["configId"], "model");
        // The switch answers with Opus's efforts, back at `default`.
        let reply = json!({ "jsonrpc": "2.0", "id": 3,
            "result": { "configOptions": options("anthropic/claude-opus-5-5", "default", &opus) } });
        let out = t.on_line(&reply.to_string());
        let s = sends(&out);
        assert_eq!(s.len(), 1, "{s:?}");
        assert_eq!(
            s[0]["params"],
            json!({ "sessionId": "S", "configId": "effort", "value": "max" })
        );
        let reply = json!({ "jsonrpc": "2.0", "id": 4,
            "result": { "configOptions": options("anthropic/claude-opus-5-5", "max", &opus) } });
        assert!(sends(&t.on_line(&reply.to_string())).is_empty());
        // Live changes; none = the agent's own default.
        let out = t.set_effort(Some("low".into()));
        assert_eq!(sends(&out)[0]["params"]["value"], "low");
        let out = t.set_effort(None);
        assert_eq!(sends(&out)[0]["params"]["value"], "default");
        // One the model doesn't offer is reported, not sent.
        let out = t.set_effort(Some("ultra".into()));
        assert!(sends(&out).is_empty());
        assert!(matches!(events(&out)[0], HarnessEvent::Notice { .. }));
    }

    #[test]
    fn legacy_modes_and_missing_selectors() {
        let mut t = ready();
        assert!(matches!(
            events(&t.set_model(Some("m".into())))[0],
            HarnessEvent::Notice { .. }
        ));
        let mut t = translator(None);
        t.initialize();
        t.on_line(r#"{"jsonrpc":"2.0","id":1,"result":{"agentCapabilities":{}}}"#);
        t.on_line(
            r#"{"jsonrpc":"2.0","id":2,"result":{"sessionId":"S","modes":{"currentModeId":"default","availableModes":[{"id":"default","name":"Default"},{"id":"autoEdit","name":"Auto edit"},{"id":"yolo","name":"YOLO"}]},"models":{"currentModelId":"gemini-3-pro","availableModels":[{"modelId":"gemini-3-pro","name":"Pro"},{"modelId":"gemini-3-flash","name":"Flash"}]}}}"#,
        );
        let out = t.set_permission_mode(Some(PermissionMode::FullAccess));
        assert_eq!(
            sends(&out)[0]["params"],
            json!({"sessionId":"S","modeId":"yolo"})
        );
        assert_eq!(sends(&out)[0]["method"], "session/set_mode");
        let out = t.set_permission_mode(Some(PermissionMode::AcceptEdits));
        assert_eq!(sends(&out)[0]["params"]["modeId"], "autoEdit");
        // No read-only mode: never fall back to a more permissive one.
        let out = t.set_permission_mode(Some(PermissionMode::ReadOnly));
        assert!(sends(&out).is_empty());
        let out = t.set_model(Some("gemini-3-flash".into()));
        assert_eq!(sends(&out)[0]["method"], "session/set_model");
        assert_eq!(sends(&out)[0]["params"]["modelId"], "gemini-3-flash");
    }

    /// As Antigravity 1.5 reports a file on Windows: the path of its URL.
    #[test]
    fn a_windows_file_is_named_without_the_urls_slash() {
        let mut t = ready();
        t.start_turn("go");
        let out = t.on_line(&update(json!({
            "sessionUpdate":"tool_call","toolCallId":"r1","kind":"read","status":"completed",
            "title":"File /C:/Users/me/media_0.png",
            "locations":[{"path":"/C:/Users/me/media_0.png"}],
            "rawInput":{"Path":"C:\\Users\\me\\media_0.png"}
        })));
        let said = format!("{:?}", events(&out));
        assert!(said.contains("C:/Users/me/media_0.png"), "{said}");
        assert!(!said.contains("/C:/"), "{said}");
    }

    #[test]
    fn a_tool_answering_with_a_picture_keeps_it() {
        let mut t = ready();
        t.start_turn("go");
        let mut out = Vec::new();
        for u in [
            json!({"sessionUpdate":"tool_call","toolCallId":"r1","title":"Read shot.png","kind":"read","status":"in_progress","rawInput":{"path":"/repo/shot.png"}}),
            json!({"sessionUpdate":"tool_call_update","toolCallId":"r1","status":"completed","content":[
                {"type":"content","content":{"type":"image","data":"iVBORw0KGgo=","mimeType":"image/png"}}
            ]}),
        ] {
            out.extend(t.on_line(&update(u)));
        }
        let images = events(&out)
            .into_iter()
            .find_map(|e| match e {
                HarnessEvent::ItemCompleted {
                    native_id,
                    tool_result: Some(result),
                    ..
                } if native_id == "r1" => Some(result.images.clone()),
                _ => None,
            })
            .expect("the read completes");
        assert_eq!(
            images,
            vec![loft_harness::ToolImage {
                mime: "image/png".into(),
                data: "iVBORw0KGgo=".into()
            }]
        );
    }

    #[test]
    fn chunks_split_into_items() {
        let mut t = ready();
        t.start_turn("go");
        let mut out = Vec::new();
        for u in [
            json!({"sessionUpdate":"agent_thought_chunk","messageId":"m1:r","content":{"type":"text","text":"think"}}),
            json!({"sessionUpdate":"agent_message_chunk","messageId":"m1","content":{"type":"text","text":"a"}}),
            json!({"sessionUpdate":"agent_message_chunk","messageId":"m1","content":{"type":"text","text":"b"}}),
            json!({"sessionUpdate":"tool_call","toolCallId":"t1","title":"ls","kind":"execute","status":"in_progress","rawInput":{"command":"ls"}}),
            json!({"sessionUpdate":"tool_call_update","toolCallId":"t1","content":[{"type":"content","content":{"type":"text","text":"a.txt\n"}}]}),
            json!({"sessionUpdate":"agent_message_chunk","messageId":"m2","content":{"type":"text","text":"c"}}),
        ] {
            out.extend(t.on_line(&update(u)));
        }
        out.extend(t.on_line(r#"{"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}"#));
        let kinds: Vec<String> = events(&out)
            .iter()
            .map(|e| match e {
                HarnessEvent::ItemStarted { native_id, .. } => format!("start {native_id}"),
                HarnessEvent::ItemDelta {
                    native_id, text, ..
                } => format!("delta {native_id} {text}"),
                HarnessEvent::ItemCompleted { native_id, .. } => format!("done {native_id}"),
                HarnessEvent::TurnCompleted { .. } => "turn".into(),
                other => format!("{other:?}"),
            })
            .collect();
        assert_eq!(
            kinds,
            vec![
                "start acp:thought:1",
                "delta acp:thought:1 think",
                "done acp:thought:1",
                "start acp:msg:2",
                "delta acp:msg:2 a",
                "delta acp:msg:2 b",
                "done acp:msg:2",
                "start t1",
                "delta t1 a.txt\n",
                "start acp:msg:3",
                "delta acp:msg:3 c",
                "done acp:msg:3",
                "done t1",
                "turn",
            ]
        );
    }

    #[test]
    fn plan_becomes_a_todo_item() {
        let mut t = ready();
        t.start_turn("go");
        let out = t.on_line(&update(json!({"sessionUpdate":"plan","entries":[
            {"content":"Edit a.txt","priority":"high","status":"completed"},
            {"content":"Reply","priority":"medium","status":"in_progress"}]})));
        let evs = events(&out);
        let HarnessEvent::ItemStarted {
            body:
                ItemBody::ToolCall {
                    tool_kind,
                    title,
                    input,
                    ..
                },
            ..
        } = evs[0]
        else {
            panic!("{out:?}")
        };
        assert_eq!(*tool_kind, ToolKind::Todo);
        assert_eq!(title, "1/2 done");
        assert_eq!(input["todos"][1]["status"], "in_progress");
        let HarnessEvent::ItemCompleted {
            tool_result: Some(r),
            ..
        } = evs[1]
        else {
            panic!()
        };
        assert_eq!(r.output, "[x] Edit a.txt\n[~] Reply");
    }

    #[test]
    fn unsupported_agent_requests_are_answered() {
        let mut t = ready();
        let out = t.on_line(
            r#"{"jsonrpc":"2.0","id":5,"method":"fs/read_text_file","params":{"path":"/x"}}"#,
        );
        let v = sends(&out)[0];
        assert_eq!(v["id"], 5);
        assert_eq!(v["error"]["code"], -32601);
    }

    #[test]
    fn auth_failure_fails_turns() {
        let mut t = translator(None);
        t.initialize();
        t.start_turn("go");
        t.on_line(r#"{"jsonrpc":"2.0","id":1,"result":{"agentCapabilities":{},"authMethods":[{"id":"login","name":"Login","description":"Run `opencode auth login` in the terminal"}]}}"#);
        let out = t.on_line(
            r#"{"jsonrpc":"2.0","id":2,"error":{"code":-32000,"message":"Authentication required"}}"#,
        );
        let HarnessEvent::TurnCompleted {
            status: TurnStatus::Failed,
            error: Some(e),
            ..
        } = events(&out)[0]
        else {
            panic!("{out:?}")
        };
        assert!(e.contains("opencode auth login"), "{e}");
        let out = t.start_turn("again");
        assert!(matches!(
            events(&out)[..],
            [
                HarnessEvent::TurnStarted,
                HarnessEvent::TurnCompleted {
                    status: TurnStatus::Failed,
                    ..
                }
            ]
        ));
    }

    #[test]
    fn interrupt_before_the_session_drops_the_prompt() {
        let mut t = translator(None);
        t.initialize();
        t.start_turn("go");
        let out = t.interrupt();
        assert!(matches!(
            events(&out)[..],
            [HarnessEvent::TurnCompleted {
                status: TurnStatus::Interrupted,
                ..
            }]
        ));
        t.on_line(r#"{"jsonrpc":"2.0","id":1,"result":{"agentCapabilities":{}}}"#);
        let out = t.on_line(r#"{"jsonrpc":"2.0","id":2,"result":{"sessionId":"S"}}"#);
        assert!(sends(&out).is_empty(), "nothing left to prompt");
    }

    #[test]
    fn unified_diff_hunks() {
        assert_eq!(
            unified_diff("f", "a\nb\nc\n", "a\nB\nc\n"),
            "--- a/f\n+++ b/f\n@@ -2,1 +2,1 @@\n-b\n+B\n"
        );
        assert_eq!(
            unified_diff("f", "", "x\n"),
            "--- a/f\n+++ b/f\n@@ -0,0 +1,1 @@\n+x\n"
        );
    }

    #[test]
    fn multiline_shell_commands_collapse_title_and_keep_full_command() {
        let script = ".venv/bin/python - <<'PY'\nfrom PIL import Image\nprint('ok')\nPY";
        // Command only in `title` (empty `rawInput`): title collapses to one
        // line while `input["command"]` preserves the full multiline script.
        let mut t = translator(None);
        let out = t.on_line(&update(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "c1",
            "kind": "execute",
            "title": script,
            "status": "in_progress",
            "rawInput": {}
        })));
        let HarnessEvent::ItemStarted {
            body:
                ItemBody::ToolCall {
                    tool,
                    tool_kind,
                    title,
                    input,
                    ..
                },
            ..
        } = &events(&out)[0]
        else {
            panic!("{out:?}")
        };
        assert_eq!(tool, "Shell");
        assert_eq!(*tool_kind, ToolKind::Command);
        assert!(!title.contains('\n'), "title must be one line: {title:?}");
        assert_eq!(
            title,
            ".venv/bin/python - <<'PY' from PIL import Image print('ok') PY"
        );
        assert_eq!(input["command"], script);

        // `CommandLine` in `rawInput` (Antigravity `run_command`) is normalized
        // to `input["command"]`.
        let out = t.on_line(&update(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "c2",
            "kind": "execute",
            "title": "Shell",
            "status": "in_progress",
            "rawInput": { "CommandLine": script }
        })));
        let HarnessEvent::ItemStarted {
            body: ItemBody::ToolCall { title, input, .. },
            ..
        } = &events(&out)[0]
        else {
            panic!("{out:?}")
        };
        assert!(!title.contains('\n'), "title must be one line: {title:?}");
        assert_eq!(input["command"], script);
    }

    fn antigravity_translator() -> Translator {
        let mut t = Translator::new("Antigravity", "/tmp/probe".into(), None, None, None, vec![]);
        t.is_antigravity = true;
        t
    }

    #[test]
    fn antigravity_1_5_14_background_command_waits_and_wakes_autonomously() {
        let mut t = antigravity_translator();
        t.initialize();
        t.start_turn("run bg");
        let fixture = include_str!("../fixtures/antigravity-1.5.14-background-command.jsonl");
        let mut lines = fixture.lines();
        // Handshake + turn 1 up through `end_turn` (lines 1..=7).
        let mut turn1 = Vec::new();
        for _ in 0..7 {
            turn1.extend(t.on_line(lines.next().unwrap()));
        }
        let evs1 = events(&turn1);
        // `call_bg1` stays open past `end_turn` and is reported via `BackgroundTasks`.
        assert!(!evs1.iter().any(|e| matches!(
            e,
            HarnessEvent::ItemCompleted { native_id, .. } if native_id == "call_bg1"
        )));
        let bg_pos = evs1
            .iter()
            .position(|e| matches!(
                e,
                HarnessEvent::BackgroundTasks(v) if v == &vec!["Sleep background task".to_owned()]
            ))
            .expect("waiting_on emitted");
        let done_pos = evs1
            .iter()
            .position(|e| {
                matches!(
                    e,
                    HarnessEvent::TurnCompleted {
                        status: TurnStatus::Completed,
                        ..
                    }
                )
            })
            .expect("turn 1 completed");
        assert!(bg_pos < done_pos, "BackgroundTasks precedes TurnCompleted");

        // Background command finishes: completes the existing item and clears `waiting_on`.
        let done_bg = t.on_line(lines.next().unwrap());
        let done_bg_evs = events(&done_bg);
        assert!(done_bg_evs.iter().any(|e| matches!(
            e,
            HarnessEvent::ItemCompleted {
                native_id,
                tool_result: Some(r),
                status: ItemStatus::Completed,
                ..
            } if native_id == "call_bg1" && r.output.contains("BG_DONE")
        )));
        assert!(done_bg_evs.iter().any(|e| matches!(
            e,
            HarnessEvent::BackgroundTasks(v) if v.is_empty()
        )));
        assert!(
            !done_bg_evs
                .iter()
                .any(|e| matches!(e, HarnessEvent::TurnStarted))
        );

        // Unsolicited reply opens an autonomous turn and arms settle after `usage_update`.
        let wake_msg = t.on_line(lines.next().unwrap());
        assert!(matches!(events(&wake_msg)[0], HarnessEvent::TurnStarted));
        assert!(!t.needs_autonomous_settle());

        let wake_usage = t.on_line(lines.next().unwrap());
        assert!(events(&wake_usage).iter().any(|e| matches!(
            e,
            HarnessEvent::ContextUsed(ContextUse { tokens: 9780, .. })
        )));
        assert!(t.needs_autonomous_settle());

        let settled = t.finish_autonomous_turn();
        assert!(matches!(
            events(&settled)[..],
            [HarnessEvent::TurnCompleted {
                status: TurnStatus::Completed,
                ..
            }]
        ));
        assert!(!t.needs_autonomous_settle());
    }

    #[test]
    fn antigravity_1_5_14_background_subagent_waits_and_wakes_autonomously() {
        let mut t = antigravity_translator();
        t.initialize();
        t.start_turn("launch subagent");
        let fixture = include_str!("../fixtures/antigravity-1.5.14-background-subagent.jsonl");
        let mut lines = fixture.lines();
        // Handshake + turn 1 through `end_turn` (lines 1..=8).
        let mut turn1 = Vec::new();
        for _ in 0..8 {
            turn1.extend(t.on_line(lines.next().unwrap()));
        }
        let evs1 = events(&turn1);
        // `invoke_subagent` uses `Role` instead of the bare "Run invoke_subagent".
        assert!(evs1.iter().any(|e| matches!(
            e,
            HarnessEvent::ItemStarted {
                body: ItemBody::ToolCall { title, .. },
                ..
            } if title == "Slow Sleeper"
        )));
        assert!(evs1.iter().any(|e| matches!(
            e,
            HarnessEvent::BackgroundTasks(v) if v == &vec!["Slow Sleeper".to_owned()]
        )));

        // Leading `usage_update` on wakeup does not start a turn prematurely.
        let pre_usage = t.on_line(lines.next().unwrap());
        assert!(
            !events(&pre_usage)
                .iter()
                .any(|e| matches!(e, HarnessEvent::TurnStarted))
        );

        // Wakeup tool call clears `waiting_on` and starts an autonomous turn.
        let wake_tool = t.on_line(lines.next().unwrap());
        let wake_evs = events(&wake_tool);
        assert!(wake_evs.iter().any(|e| matches!(
            e,
            HarnessEvent::BackgroundTasks(v) if v.is_empty()
        )));
        assert!(
            wake_evs
                .iter()
                .any(|e| matches!(e, HarnessEvent::TurnStarted))
        );
        assert!(!t.needs_autonomous_settle());

        // Tool finishes, reply streams, `usage_update` arms settle.
        for _ in 0..3 {
            t.on_line(lines.next().unwrap());
        }
        assert!(t.needs_autonomous_settle());
        let settled = t.finish_autonomous_turn();
        assert!(matches!(
            events(&settled)[..],
            [HarnessEvent::TurnCompleted {
                status: TurnStatus::Completed,
                ..
            }]
        ));
    }

    #[test]
    fn antigravity_1_5_14_subagent_that_returns_before_end_turn_does_not_wait() {
        let mut t = antigravity_translator();
        t.initialize();
        t.start_turn("fast subagent");
        t.on_line(r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentCapabilities":{},"agentInfo":{"name":"Antigravity ACP Server","version":"1.5.14"}}}"#);
        t.on_line(r#"{"jsonrpc":"2.0","id":2,"result":{"sessionId":"S"}}"#);
        t.on_line(&update(json!({
            "sessionUpdate": "tool_call", "toolCallId": "c1", "name": "invoke_subagent",
            "status": "in_progress", "kind": "other", "title": "Run invoke_subagent",
            "rawInput": {"Role": "Quick Checker"}
        })));
        t.on_line(&update(json!({
            "sessionUpdate": "tool_call_update", "toolCallId": "c1", "name": "invoke_subagent",
            "status": "completed", "kind": "other", "title": "Run invoke_subagent",
            "rawInput": {"Role": "Quick Checker"}
        })));
        // Step 1: "Waiting..."
        t.on_line(&update(json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Waiting."}})));
        t.on_line(&update(
            json!({"sessionUpdate": "usage_update", "used": 9600, "size": 1048576}),
        ));
        // Step 2: subagent already replied in the same prompt!
        t.on_line(&update(json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Returned!"}})));
        t.on_line(&update(
            json!({"sessionUpdate": "usage_update", "used": 9800, "size": 1048576}),
        ));
        let out = t.on_line(r#"{"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}"#);
        assert!(
            !events(&out)
                .iter()
                .any(|e| matches!(e, HarnessEvent::BackgroundTasks(_)))
        );
    }

    #[test]
    fn antigravity_1_5_16_daemon_does_not_wait_but_wakeup_starts_and_finishes_turn() {
        let mut t = antigravity_translator();
        t.initialize();
        t.start_turn("start daemon");
        let fixture = include_str!("../fixtures/antigravity-1.5.16-daemon-wakeup.jsonl");
        let mut lines = fixture.lines();
        // Handshake + turn 1 through `end_turn` (lines 1..=7).
        let mut turn1 = Vec::new();
        for _ in 0..7 {
            turn1.extend(t.on_line(lines.next().unwrap()));
        }
        let evs1 = events(&turn1);
        // `IsDaemon: true` is closed cleanly and does NOT put the thread into `waiting_on`.
        assert!(evs1.iter().any(|e| matches!(
            e,
            HarnessEvent::ItemCompleted { native_id, status: ItemStatus::Completed, .. }
                if native_id == "call_daemon1"
        )));
        assert!(
            !evs1
                .iter()
                .any(|e| matches!(e, HarnessEvent::BackgroundTasks(_)))
        );

        // Late exit update for the retired daemon produces no duplicate item or turn.
        let daemon_exit = t.on_line(lines.next().unwrap());
        assert!(events(&daemon_exit).is_empty());

        // Leading usage_update does not start a turn; the wakeup tool call does.
        t.on_line(lines.next().unwrap());
        let wake_tool = t.on_line(lines.next().unwrap());
        assert!(
            events(&wake_tool)
                .iter()
                .any(|e| matches!(e, HarnessEvent::TurnStarted))
        );
        assert!(!t.needs_autonomous_settle());

        // Tool completes, reply arrives, usage_update arms settle.
        for _ in 0..3 {
            t.on_line(lines.next().unwrap());
        }
        assert!(t.needs_autonomous_settle());
        let settled = t.finish_autonomous_turn();
        assert!(matches!(
            events(&settled)[..],
            [HarnessEvent::TurnCompleted {
                status: TurnStatus::Completed,
                ..
            }]
        ));
    }

    #[test]
    fn antigravity_autonomous_turn_supports_steer_and_interrupt() {
        // Steer promotes an autonomous turn to a normal prompt-backed turn.
        let mut t = antigravity_translator();
        t.initialize();
        t.on_line(r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentCapabilities":{},"agentInfo":{"name":"Antigravity ACP Server","version":"1.5.16"}}}"#);
        t.on_line(r#"{"jsonrpc":"2.0","id":2,"result":{"sessionId":"S"}}"#);
        let out = t.on_line(&update(json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Woke up."}})));
        assert!(matches!(events(&out)[0], HarnessEvent::TurnStarted));
        t.on_line(&update(
            json!({"sessionUpdate": "usage_update", "used": 1000, "size": 1048576}),
        ));
        assert!(t.needs_autonomous_settle());

        let steered = t.steer_with("keep going", Vec::new());
        assert_eq!(sends(&steered)[0]["method"], "session/prompt");
        assert!(!t.needs_autonomous_settle());
        let done = t.on_line(r#"{"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}"#);
        assert!(matches!(
            events(&done)[..],
            [HarnessEvent::TurnCompleted {
                status: TurnStatus::Completed,
                ..
            }]
        ));

        // Interrupt cancels and immediately completes an autonomous turn.
        t.on_line(&update(json!({"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": "Thinking..."}})));
        let cancelled = t.interrupt();
        assert_eq!(sends(&cancelled)[0]["method"], "session/cancel");
        assert!(events(&cancelled).iter().any(|e| matches!(
            e,
            HarnessEvent::TurnCompleted {
                status: TurnStatus::Interrupted,
                ..
            }
        )));
    }

    #[test]
    fn antigravity_closes_reply_stream_on_usage_update() {
        let mut t = antigravity_translator();
        t.initialize();
        t.start_turn("wait");
        t.on_line(r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentCapabilities":{},"agentInfo":{"name":"Antigravity ACP Server","version":"1.5.16"}}}"#);
        t.on_line(r#"{"jsonrpc":"2.0","id":2,"result":{"sessionId":"S"}}"#);
        let msg = t.on_line(&update(json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Waiting sub8."}})));
        let msg_id = match events(&msg)[0] {
            HarnessEvent::ItemStarted { native_id, .. } => native_id.clone(),
            other => panic!("{other:?}"),
        };
        let after = t.on_line(&update(
            json!({"sessionUpdate": "usage_update", "used": 10663, "size": 1048576}),
        ));
        assert!(events(&after).iter().any(|e| matches!(
            e,
            HarnessEvent::ItemCompleted { native_id, status: ItemStatus::Completed, .. }
                if native_id == &msg_id
        )));
    }

    #[test]
    fn non_antigravity_acp_does_not_start_autonomous_turns_or_keep_open_tools() {
        let mut t = ready();
        t.start_turn("go");
        t.on_line(&update(json!({
            "sessionUpdate": "tool_call", "toolCallId": "t1", "title": "sleep 5",
            "kind": "execute", "status": "in_progress", "rawInput": {"command": "sleep 5"}
        })));
        let done = t.on_line(r#"{"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}"#);
        assert!(events(&done).iter().any(|e| matches!(
            e,
            HarnessEvent::ItemCompleted { native_id, .. } if native_id == "t1"
        )));
        assert!(
            !events(&done)
                .iter()
                .any(|e| matches!(e, HarnessEvent::BackgroundTasks(_)))
        );
        let stray = t.on_line(&update(json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "later"}})));
        assert!(
            !events(&stray)
                .iter()
                .any(|e| matches!(e, HarnessEvent::TurnStarted))
        );
    }

    #[test]
    fn initialize_advertises_form_elicitation_only() {
        let params = initialize_params();
        assert_eq!(
            params["clientCapabilities"]["elicitation"]["form"],
            json!({})
        );
        assert!(
            params["clientCapabilities"]["elicitation"]
                .get("url")
                .is_none()
        );
    }

    #[test]
    fn antigravity_elicitation_fixture_opens_question_widget_and_encodes_reply() {
        use loft_protocol::QuestionAnswer;

        let fixture = include_str!("../fixtures/antigravity-1.5.22-elicitation.jsonl");
        let mut lines = fixture.lines();
        let mut t = antigravity_translator();
        t.initialize();
        t.start_turn("ask me two questions");
        t.on_line(lines.next().unwrap()); // initialize
        t.on_line(lines.next().unwrap()); // session/new

        // `ask_question` tool_call normalizes to `AskUserQuestion` so the UI
        // renders it as a question record rather than a raw tool line.
        let started = t.on_line(lines.next().unwrap());
        assert!(events(&started).iter().any(|e| matches!(
            e,
            HarnessEvent::ItemStarted {
                native_id,
                body: ItemBody::ToolCall { tool, .. },
                ..
            } if native_id == "call_q1" && tool == "AskUserQuestion"
        )));

        // Pending update while waiting for elicitation.
        t.on_line(lines.next().unwrap());

        // `elicitation/create` pairs `q1`+`q1_other` and `q2`+`q2_other` into 2 Questions.
        let elicited = t.on_line(lines.next().unwrap());
        let (req_id, questions, related) = events(&elicited)
            .into_iter()
            .find_map(|e| match e {
                HarnessEvent::RequestOpened {
                    native_id,
                    kind: RequestKind::Question,
                    detail,
                    options,
                    related_item,
                    ..
                } => {
                    assert_eq!(
                        options,
                        &vec![
                            DecisionKind::AllowOnce,
                            DecisionKind::Deny,
                            DecisionKind::DenyAndStop
                        ]
                    );
                    let qs: Vec<Question> =
                        serde_json::from_value(detail["questions"].clone()).unwrap();
                    Some((native_id.clone(), qs, related_item.clone()))
                }
                _ => None,
            })
            .expect("RequestKind::Question opened");
        assert_eq!(req_id, "1");
        assert_eq!(related.as_deref(), Some("call_q1"));
        assert_eq!(questions.len(), 2);
        assert_eq!(questions[0].id, "q1");
        assert_eq!(questions[0].question, "Which color?");
        assert!(!questions[0].multi_select);
        assert!(questions[0].allow_other);
        assert_eq!(
            questions[0]
                .options
                .iter()
                .map(|o| o.label.as_str())
                .collect::<Vec<_>>(),
            vec!["Red", "Blue"]
        );
        assert_eq!(questions[1].id, "q2");
        assert_eq!(questions[1].question, "Which extras?");
        assert!(questions[1].multi_select);
        assert!(questions[1].allow_other);
        assert_eq!(
            questions[1]
                .options
                .iter()
                .map(|o| o.label.as_str())
                .collect::<Vec<_>>(),
            vec!["Tests", "Docs"]
        );

        // Answering maps labels back to `const` values and custom text to `*_other`.
        let reply = RequestReply {
            answers: vec![
                QuestionAnswer {
                    id: "q1".into(),
                    answers: vec!["Red".into()],
                },
                QuestionAnswer {
                    id: "q2".into(),
                    answers: vec!["Tests".into(), "Docs".into(), "custom".into()],
                },
            ],
            message: None,
        };
        let responded = t.respond_with("1", DecisionKind::AllowOnce, Some(&reply));
        assert_eq!(
            sends(&responded),
            vec![&json!({
                "jsonrpc": "2.0",
                "id": "1",
                "result": {
                    "action": "accept",
                    "content": {
                        "q1": "1",
                        "q2": ["1", "2"],
                        "q2_other": "custom"
                    }
                }
            })]
        );
        assert!(events(&responded).iter().any(|e| matches!(
            e,
            HarnessEvent::RequestResolved { native_id } if native_id == "1"
        )));

        // Remaining updates finish the tool call and turn cleanly.
        let mut rest = Vec::new();
        for line in lines {
            rest.extend(t.on_line(line));
        }
        assert!(events(&rest).iter().any(|e| matches!(
            e,
            HarnessEvent::ItemCompleted { native_id, status: ItemStatus::Completed, .. }
                if native_id == "call_q1"
        )));
        assert!(events(&rest).iter().any(|e| matches!(
            e,
            HarnessEvent::TurnCompleted {
                status: TurnStatus::Completed,
                ..
            }
        )));
    }

    #[test]
    fn elicitation_other_only_decline_cancel_and_interrupt() {
        use loft_protocol::QuestionAnswer;

        let req = |id: &str| {
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "elicitation/create",
                "params": {
                    "sessionId": "S",
                    "mode": "form",
                    "message": "The agent has a question.",
                    "requestedSchema": {
                        "type": "object",
                        "properties": {
                            "q1": {
                                "type": "string",
                                "title": "Which DB?",
                                "oneOf": [
                                    {"const": "1", "title": "(Recommended) SQLite"},
                                    {"const": "2", "title": "Postgres"}
                                ]
                            },
                            "q1_other": {
                                "type": "string",
                                "title": "Other"
                            }
                        }
                    }
                }
            })
            .to_string()
        };

        // Custom-only answer omits `q1` and populates `q1_other`.
        let mut t = ready();
        t.start_turn("go");
        t.on_line(&req("e1"));
        let reply = RequestReply {
            answers: vec![QuestionAnswer {
                id: "q1".into(),
                answers: vec!["DuckDB".into()],
            }],
            message: None,
        };
        let out = t.respond_with("e1", DecisionKind::AllowOnce, Some(&reply));
        assert_eq!(
            sends(&out)[0]["result"],
            json!({ "action": "accept", "content": { "q1_other": "DuckDB" } })
        );

        // Skip (Deny) sends `decline`.
        t.on_line(&req("e2"));
        let out = t.respond_with("e2", DecisionKind::Deny, None);
        assert_eq!(sends(&out)[0]["result"], json!({ "action": "decline" }));

        // Stop (DenyAndStop) sends `cancel` and `session/cancel`.
        t.on_line(&req("e3"));
        let out = t.respond_with("e3", DecisionKind::DenyAndStop, None);
        assert_eq!(sends(&out)[0]["result"], json!({ "action": "cancel" }));
        assert_eq!(sends(&out)[1]["method"], "session/cancel");

        // Interrupting while an elicitation is open replies `cancel`.
        let mut t2 = ready();
        t2.start_turn("go");
        t2.on_line(&req("e4"));
        let out = t2.interrupt();
        assert_eq!(sends(&out)[0]["method"], "session/cancel");
        assert_eq!(sends(&out)[1]["id"], "e4");
        assert_eq!(sends(&out)[1]["result"], json!({ "action": "cancel" }));
        assert!(events(&out).iter().any(|e| matches!(
            e,
            HarnessEvent::RequestResolved { native_id } if native_id == "e4"
        )));
    }

    #[test]
    fn elicitation_handles_all_form_schema_types_and_rejects_unsupported() {
        use loft_protocol::QuestionAnswer;

        let mut t = ready();
        t.start_turn("configure");

        // Unsupported URL mode returns -32602.
        let url_out = t.on_line(
            &json!({
                "jsonrpc": "2.0",
                "id": 44,
                "method": "elicitation/create",
                "params": {
                    "sessionId": "S",
                    "mode": "url",
                    "elicitationId": "oauth-1",
                    "url": "https://example.com/auth",
                    "message": "Sign in"
                }
            })
            .to_string(),
        );
        assert_eq!(sends(&url_out)[0]["error"]["code"], -32602);
        assert!(events(&url_out).is_empty());

        // Unsupported property type returns -32602.
        let bad_prop = t.on_line(
            &json!({
                "jsonrpc": "2.0",
                "id": 45,
                "method": "elicitation/create",
                "params": {
                    "sessionId": "S",
                    "mode": "form",
                    "message": "Bad",
                    "requestedSchema": {
                        "type": "object",
                        "properties": {
                            "nested": { "type": "object" }
                        }
                    }
                }
            })
            .to_string(),
        );
        assert_eq!(sends(&bad_prop)[0]["error"]["code"], -32602);

        // Full restricted JSON Schema: string, integer, number, boolean, plain enum,
        // items.enum, plus numeric key ordering (q2 before q10).
        let form = t.on_line(
            &json!({
                "jsonrpc": "2.0",
                "id": 46,
                "method": "elicitation/create",
                "params": {
                    "sessionId": "S",
                    "mode": "form",
                    "message": "Project settings",
                    "requestedSchema": {
                        "type": "object",
                        "properties": {
                            "q10": { "type": "boolean", "title": "Enable Logging" },
                            "q2": { "type": "integer", "title": "Port" },
                            "q3": { "type": "number", "title": "Timeout" },
                            "q1": { "type": "string", "title": "Name" },
                            "q4": { "type": "string", "title": "Color", "enum": ["Red", "Blue"] },
                            "q5": { "type": "array", "title": "Tags", "items": { "type": "string", "enum": ["cli", "web"] } }
                        }
                    }
                }
            })
            .to_string(),
        );
        let qs: Vec<Question> = match events(&form)[0] {
            HarnessEvent::RequestOpened { detail, .. } => {
                serde_json::from_value(detail["questions"].clone()).unwrap()
            }
            other => panic!("{other:?}"),
        };
        assert_eq!(
            qs.iter().map(|q| q.id.as_str()).collect::<Vec<_>>(),
            vec!["q1", "q2", "q3", "q4", "q5", "q10"]
        );
        let reply = RequestReply {
            answers: vec![
                QuestionAnswer {
                    id: "q1".into(),
                    answers: vec!["demo".into()],
                },
                QuestionAnswer {
                    id: "q2".into(),
                    answers: vec!["8080".into()],
                },
                QuestionAnswer {
                    id: "q3".into(),
                    answers: vec!["1.5".into()],
                },
                QuestionAnswer {
                    id: "q4".into(),
                    answers: vec!["Blue".into()],
                },
                QuestionAnswer {
                    id: "q5".into(),
                    answers: vec!["cli".into(), "web".into()],
                },
                QuestionAnswer {
                    id: "q10".into(),
                    answers: vec!["Yes".into()],
                },
            ],
            message: None,
        };
        let out = t.respond_with("46", DecisionKind::AllowOnce, Some(&reply));
        assert_eq!(
            sends(&out)[0]["result"],
            json!({
                "action": "accept",
                "content": {
                    "q1": "demo",
                    "q2": 8080,
                    "q3": 1.5,
                    "q4": "Blue",
                    "q5": ["cli", "web"],
                    "q10": true
                }
            })
        );
    }

    #[test]
    fn opencode_fixture_emits_available_commands() {
        let mut t = translator(None);
        t.initialize();
        let all: Vec<_> = FIXTURE.lines().flat_map(|l| t.on_line(l)).collect();
        let cmds = events(&all)
            .into_iter()
            .find_map(|e| match e {
                HarnessEvent::CommandsAvailable(cmds) => Some(cmds),
                _ => None,
            })
            .expect("CommandsAvailable from opencode fixture");
        let names: Vec<&str> = cmds.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["init", "review", "goal", "compact"]);
        assert!(cmds.iter().all(|c| c.builtin));
        assert_eq!(cmds[0].description, "guided AGENTS.md setup");
    }

    #[test]
    fn antigravity_available_commands_includes_usage_once() {
        let mut t = ready();
        t.is_antigravity = true;
        let out = t.on_line(&update(json!({
            "sessionUpdate": "available_commands_update",
            "availableCommands": [
                { "name": "goal", "description": "Run until done." },
                { "name": "/compact", "description": "Compact history." }
            ]
        })));
        let cmds = match events(&out)[..] {
            [HarnessEvent::CommandsAvailable(cmds)] => cmds,
            ref other => panic!("expected CommandsAvailable, got {other:?}"),
        };
        let names: Vec<&str> = cmds.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["goal", "compact", "usage"]);
        assert!(cmds[2].builtin);

        // If the agent already lists `usage`, don't duplicate it.
        let out = t.on_line(&update(json!({
            "sessionUpdate": "available_commands_update",
            "availableCommands": [
                { "name": "usage", "description": "Custom usage" }
            ]
        })));
        let cmds = match events(&out)[..] {
            [HarnessEvent::CommandsAvailable(cmds)] => cmds,
            ref other => panic!("expected CommandsAvailable, got {other:?}"),
        };
        assert_eq!(cmds.len(), 1);
        assert_eq!(cmds[0].description, "Custom usage");
    }

    #[test]
    fn kiro_available_commands_keep_hints_and_distinguish_skills() {
        let mut t = ready();
        t.is_kiro = true;
        let out = t.on_line(&update(json!({
            "sessionUpdate": "available_commands_update",
            "availableCommands": [
                {
                    "name": "general-task-execution",
                    "description": "Delegate a task",
                    "input": { "hint": "task to delegate" },
                    "_meta": { "kiro": { "type": "custom-agent", "resource": { "resourceType": "agent", "source": { "origin": "bundled" } } } }
                },
                {
                    "name": "my-skill",
                    "description": "A user skill",
                    "input": { "hint": "optional context" },
                    "_meta": { "kiro": { "type": "skill", "resource": { "resourceType": "skill", "source": { "origin": "user" } } } }
                }
            ]
        })));
        let cmds = match events(&out)[..] {
            [HarnessEvent::CommandsAvailable(cmds)] => cmds,
            ref other => panic!("expected CommandsAvailable, got {other:?}"),
        };
        let names: Vec<&str> = cmds.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["general-task-execution", "my-skill", "compact", "context"]
        );
        assert_eq!(cmds[0].argument_hint, "task to delegate");
        assert!(cmds[0].builtin);
        assert_eq!(cmds[1].argument_hint, "optional context");
        assert!(!cmds[1].builtin);
        assert!(cmds[2].builtin && cmds[3].builtin);
    }

    #[test]
    fn kiro_compact_uses_extension_rpc_and_completes_turn() {
        let mut t = ready();
        t.is_kiro = true;
        let out = t.start_turn("/compact");
        assert!(matches!(events(&out)[..], [HarnessEvent::TurnStarted]));
        let sent = sends(&out);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0]["method"], "_kiro/session/compact");
        assert_eq!(sent[0]["params"]["sessionId"], "S");
        let id = sent[0]["id"].as_u64().unwrap();

        let done = t.on_line(
            &json!({ "jsonrpc": "2.0", "id": id, "result": { "success": true } }).to_string(),
        );
        assert!(events(&done).iter().any(|e| matches!(
            e,
            HarnessEvent::TurnCompleted {
                status: TurnStatus::Completed,
                error: None,
                ..
            }
        )));
    }

    #[test]
    fn kiro_context_query_and_session_info_update_build_context_card() {
        let mut t = ready();
        t.is_kiro = true;
        let out = t.query_context();
        let sent = sends(&out);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0]["method"], "_kiro/session/context");
        let id = sent[0]["id"].as_u64().unwrap();

        // Kiro answers `result: null` and pushes `session_info_update`.
        let ack = t.on_line(&json!({ "jsonrpc": "2.0", "id": id, "result": null }).to_string());
        assert!(ack.is_empty());

        let info_out = t.on_line(&update(json!({
            "sessionUpdate": "session_info_update",
            "_meta": {
                "kiro": {
                    "kind": "context_usage",
                    "usagePercentage": 2.0,
                    "summarizationThreshold": 80,
                    "breakdown": {
                        "contextFiles": {
                            "tokens": 12000,
                            "items": [{ "name": "AGENTS.md", "uri": "file:///repo/AGENTS.md", "tokens": 12000 }]
                        },
                        "tools": { "tokens": 4000, "builtin": { "tokens": 3000 }, "mcp": { "tokens": 1000 } },
                        "memory": { "tokens": 0 },
                        "yourPrompts": { "tokens": 2500 },
                        "kiroResponses": { "tokens": 1500 },
                        "sessionFiles": { "tokens": 0, "items": [] }
                    }
                }
            }
        })));
        assert!(events(&info_out).iter().any(|e| matches!(
            e,
            HarnessEvent::ContextUsed(ContextUse {
                tokens: 20_000,
                window: Some(1_000_000)
            })
        )));
        let card = info_out
            .iter()
            .find_map(|o| match o {
                Out::QueryReply(Ok(v)) => Some(v),
                _ => None,
            })
            .expect("QueryReply for Kiro /context");
        assert_eq!(card["totalTokens"], 20_000);
        assert_eq!(card["maxTokens"], 1_000_000);
        assert_eq!(card["isAutoCompactEnabled"], true);
        assert_eq!(card["autoCompactThreshold"], 800_000);
        assert_eq!(card["memoryFiles"][0]["path"], "/repo/AGENTS.md");
        assert_eq!(card["messageBreakdown"]["userMessageTokens"], 2500);
    }

    #[test]
    fn available_commands_kept_during_session_load_replay_and_filtered_by_session() {
        let mut t = translator(Some("S"));
        t.initialize();
        t.on_line(
            r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentCapabilities":{"loadSession":true}}}"#,
        );
        // `replaying` is now true until `session/load` completes.
        assert!(t.replaying);
        let out = t.on_line(&update(json!({
            "sessionUpdate": "available_commands_update",
            "availableCommands": [{ "name": "compact", "description": "Compact" }]
        })));
        assert!(matches!(
            events(&out)[..],
            [HarnessEvent::CommandsAvailable(_)]
        ));

        // Once session `S` is active, a child session's update is ignored.
        t.on_line(r#"{"jsonrpc":"2.0","id":2,"result":{"sessionId":"S"}}"#);
        let child = json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "child-session",
                "update": {
                    "sessionUpdate": "available_commands_update",
                    "availableCommands": [{ "name": "other", "description": "Ignored" }]
                }
            }
        })
        .to_string();
        assert!(events(&t.on_line(&child)).is_empty());
    }

    #[test]
    fn kiro_steering_uses_extension_rpc_and_replays_fixture() {
        let mut t = Translator::new("Kiro", "/tmp/probe".into(), None, None, None, vec![]);
        t.is_kiro = true;
        t.initialize();
        let turn_fixture = include_str!("../fixtures/kiro-3.6.0-turn.jsonl");
        let mut setup = turn_fixture.lines();
        t.on_line(setup.next().unwrap());
        t.on_line(setup.next().unwrap());

        let start = t.start_turn("Run `sleep 3 && echo done`");
        assert_eq!(sends(&start)[0]["method"], "session/prompt");
        assert_eq!(sends(&start)[0]["id"], 3);

        let fixture = include_str!("../fixtures/kiro-3.8.1-steering.jsonl");
        let lines: Vec<&str> = fixture.lines().collect();
        // Pre-steer text and tool call arrive while prompt 3 is active.
        t.on_line(lines[0]);
        t.on_line(lines[1]);

        let steered = t.steer_with("Reply with the exact word PINEAPPLE.", Vec::new());
        let sent = sends(&steered);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0]["method"], "_session/steer");
        assert_eq!(sent[0]["id"], 4);
        assert_eq!(sent[0]["params"]["sessionId"], "S");
        assert_eq!(
            sent[0]["params"]["message"],
            "Reply with the exact word PINEAPPLE."
        );
        // Original `session/prompt` stays active; `_session/steer` does not replace it.
        assert_eq!(t.active_prompt, Some(3));

        // Replay `steering_queued`, the `_session/steer` ack, tool completion,
        // `steering_injected`, the steered reply, `steering_cleared`, and the
        // original prompt completion.
        let mut all_out = Vec::new();
        for line in &lines[2..] {
            all_out.extend(t.on_line(line));
        }
        let all_events = events(&all_out);
        assert!(all_events.iter().any(|e| matches!(
            e,
            HarnessEvent::ItemDelta {
                channel: DeltaChannel::Text,
                text,
                ..
            } if text == "PINEAPPLE"
        )));
        let completed: Vec<_> = all_events
            .iter()
            .filter(|e| matches!(e, HarnessEvent::TurnCompleted { .. }))
            .collect();
        assert_eq!(completed.len(), 1);
        assert!(matches!(
            completed[0],
            HarnessEvent::TurnCompleted {
                status: TurnStatus::Completed,
                ..
            }
        ));
    }

    /// OpenCode with an open session `S` and prompt 3 running; `init` is the
    /// `_meta` it announces.
    fn opencode_working(init: Value) -> Translator {
        let mut t = translator(None);
        t.is_opencode = true;
        t.initialize();
        t.on_value(&json!({ "jsonrpc": "2.0", "id": 1, "result": {
            "protocolVersion": 1,
            "agentCapabilities": { "promptCapabilities": { "image": true } },
            "_meta": init } }));
        t.on_line(r#"{"jsonrpc":"2.0","id":2,"result":{"sessionId":"S"}}"#);
        assert_eq!(sends(&t.start_turn("work"))[0]["id"], 3);
        t
    }

    fn steerable_opencode() -> Translator {
        opencode_working(json!({ "steering": { "supported": true } }))
    }

    fn completed(out: &[Out]) -> Vec<TurnStatus> {
        events(out)
            .iter()
            .filter_map(|e| match e {
                HarnessEvent::TurnCompleted { status, .. } => Some(*status),
                _ => None,
            })
            .collect()
    }

    const PROMPT_REQUIRED: &str = r#"{"jsonrpc":"2.0","id":4,"result":{"outcome":"promptRequired","reason":"noRunningTurn"}}"#;
    const PROMPT_DONE: &str = r#"{"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn","usage":{"inputTokens":10,"outputTokens":1}}}"#;

    #[test]
    fn opencode_steering_replays_fixture() {
        let mut t = steerable_opencode();
        let lines: Vec<&str> = include_str!("../fixtures/opencode-2.7.0-steering.jsonl")
            .lines()
            .collect();
        let answer = lines.iter().position(|l| l.contains("injected")).unwrap();
        for line in &lines[..answer] {
            t.on_line(line);
        }
        let steered = t.steer_with("skip the rest", vec![("image/png".into(), "AA==".into())]);
        assert_eq!(
            sends(&steered),
            [&json!({
                "jsonrpc": "2.0", "id": 4, "method": "_session/steering",
                "params": { "sessionId": "S", "prompt": [
                    { "type": "text", "text": "skip the rest" },
                    { "type": "image", "mimeType": "image/png", "data": "AA==" },
                ] }
            })]
        );
        // The turn's own prompt still ends it.
        assert_eq!(t.active_prompt, Some(3));
        let out: Vec<_> = lines[answer..].iter().flat_map(|l| t.on_line(l)).collect();
        assert!(sends(&out).is_empty());
        assert!(events(&out).iter().any(
            |e| matches!(e, HarnessEvent::ItemDelta { text, .. } if text.contains("PINEAPPLE"))
        ));
        assert_eq!(completed(&out), [TurnStatus::Completed]);
    }

    /// Sent before OpenCode counts the turn as running, it goes in once the
    /// agent is seen working.
    #[test]
    fn opencode_steering_too_early_goes_in_later() {
        let mut t = steerable_opencode();
        t.steer_with("also this", Vec::new());
        assert!(t.on_line(PROMPT_REQUIRED).is_empty());
        let out = t.on_line(&update(json!({
            "sessionUpdate": "agent_thought_chunk",
            "content": { "type": "text", "text": "Hm" }
        })));
        let sent = sends(&out);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0]["method"], "_session/steering");
        assert_eq!(sent[0]["params"]["prompt"][0]["text"], "also this");
        t.on_line(r#"{"jsonrpc":"2.0","id":5,"result":{"outcome":"injected"}}"#);
        assert_eq!(completed(&t.on_line(PROMPT_DONE)), [TurnStatus::Completed]);
    }

    /// The turn ended as the message was sent: whichever answer comes first,
    /// the message is the same turn's next prompt.
    #[test]
    fn opencode_steering_too_late_becomes_the_next_prompt() {
        for answers in [
            [PROMPT_REQUIRED, PROMPT_DONE],
            [PROMPT_DONE, PROMPT_REQUIRED],
        ] {
            let mut t = steerable_opencode();
            t.steer_with("one more thing", Vec::new());
            assert!(t.on_line(answers[0]).is_empty());
            let out = t.on_line(answers[1]);
            assert!(completed(&out).is_empty());
            let sent = sends(&out);
            assert_eq!(sent.len(), 1);
            assert_eq!(sent[0]["method"], "session/prompt");
            assert_eq!(sent[0]["params"]["prompt"][0]["text"], "one more thing");
            let out = t.on_line(
                r#"{"jsonrpc":"2.0","id":5,"result":{"stopReason":"end_turn","usage":{"inputTokens":5,"outputTokens":2}}}"#,
            );
            // One turn, with the tokens of both prompts.
            assert!(events(&out).iter().any(|e| matches!(
                e,
                HarnessEvent::TurnCompleted { status: TurnStatus::Completed, usage: Some(u), .. }
                    if u.input_tokens == 15 && u.output_tokens == 3
            )));
        }
    }

    #[test]
    fn opencode_turn_waits_for_a_steering_answer() {
        let mut t = steerable_opencode();
        t.steer_with("quick", Vec::new());
        assert!(t.on_line(PROMPT_DONE).is_empty());
        let out = t.on_line(r#"{"jsonrpc":"2.0","id":4,"result":{"outcome":"injected"}}"#);
        assert_eq!(completed(&out), [TurnStatus::Completed]);

        // Stopping doesn't wait for an answer that never comes.
        let mut t = steerable_opencode();
        t.steer_with("quick", Vec::new());
        t.on_line(PROMPT_DONE);
        let out = t.interrupt();
        assert_eq!(completed(&out), [TurnStatus::Interrupted]);
        assert!(sends(&out).is_empty());
        assert!(t.on_line(PROMPT_REQUIRED).is_empty());
    }

    /// Versions without steering refuse a second prompt while one runs.
    #[test]
    fn older_opencode_gets_the_message_when_the_prompt_ends() {
        let mut t = opencode_working(Value::Null);
        for text in ["first", "second"] {
            let out = t.steer_with(text, Vec::new());
            assert!(sends(&out).is_empty());
            assert!(matches!(
                events(&out)[..],
                [HarnessEvent::Notice {
                    level: NoticeLevel::Info,
                    ..
                }]
            ));
        }
        let out = t.on_line(PROMPT_DONE);
        assert!(completed(&out).is_empty());
        assert_eq!(sends(&out)[0]["method"], "session/prompt");
        assert_eq!(
            sends(&out)[0]["params"]["prompt"][0]["text"],
            "first\n\nsecond"
        );
    }

    #[test]
    fn opencode_steering_refused_or_stopped() {
        // Refused: said once, not tried again, and sent when the prompt ends.
        let mut t = steerable_opencode();
        t.steer_with("this", Vec::new());
        let out =
            t.on_line(r#"{"jsonrpc":"2.0","id":4,"error":{"code":-32603,"message":"no such"}}"#);
        assert!(matches!(
            &events(&out)[..],
            [HarnessEvent::Notice { level: NoticeLevel::Warning, text }] if text.contains("no such")
        ));
        let chunk = update(json!({
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": "Hi" }
        }));
        assert!(sends(&t.on_line(&chunk)).is_empty());
        assert_eq!(
            sends(&t.on_line(PROMPT_DONE))[0]["method"],
            "session/prompt"
        );

        // Stopped: the turn ends, and says the message wasn't read.
        let mut t = steerable_opencode();
        t.steer_with("this", Vec::new());
        t.on_line(PROMPT_REQUIRED);
        assert_eq!(sends(&t.interrupt())[0]["method"], "session/cancel");
        let out = t.on_line(r#"{"jsonrpc":"2.0","id":3,"result":{"stopReason":"cancelled"}}"#);
        assert!(sends(&out).is_empty());
        assert_eq!(completed(&out), [TurnStatus::Interrupted]);
        assert!(events(&out).iter().any(
            |e| matches!(e, HarnessEvent::Notice { text, .. } if text.contains("send it again"))
        ));
    }

    #[test]
    fn kiro_steering_splits_open_text_stream_on_injection() {
        let mut t = Translator::new("Kiro", "/tmp/probe".into(), None, None, None, vec![]);
        t.is_kiro = true;
        t.initialize();
        let turn_fixture = include_str!("../fixtures/kiro-3.6.0-turn.jsonl");
        let mut setup = turn_fixture.lines();
        t.on_line(setup.next().unwrap());
        t.on_line(setup.next().unwrap());
        t.start_turn("explain something");

        let pre = t.on_line(&update(json!({
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": "Before steer." }
        })));
        let pre_id = events(&pre)
            .into_iter()
            .find_map(|e| match e {
                HarnessEvent::ItemStarted { native_id, .. } => Some(native_id),
                _ => None,
            })
            .expect("initial message item");

        t.steer_with("Change direction.", Vec::new());
        t.on_line(r#"{"jsonrpc":"2.0","id":4,"result":{"queued":true,"messageId":"steer-1"}}"#);

        let injected = t.on_line(&update(json!({
            "sessionUpdate": "session_info_update",
            "_meta": { "kiro": { "kind": "steering_injected", "messageId": "steer-1" } }
        })));
        assert!(events(&injected).iter().any(|e| matches!(
            e,
            HarnessEvent::ItemCompleted { native_id, .. } if native_id == pre_id
        )));

        let post = t.on_line(&update(json!({
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": "After steer." }
        })));
        let post_id = events(&post)
            .into_iter()
            .find_map(|e| match e {
                HarnessEvent::ItemStarted { native_id, .. } => Some(native_id),
                _ => None,
            })
            .expect("new message item after steer injection");
        assert_ne!(pre_id, post_id);
    }

    #[test]
    fn kiro_steering_error_and_images_leave_turn_running() {
        let mut t = Translator::new("Kiro", "/tmp/probe".into(), None, None, None, vec![]);
        t.is_kiro = true;
        t.initialize();
        let turn_fixture = include_str!("../fixtures/kiro-3.6.0-turn.jsonl");
        let mut setup = turn_fixture.lines();
        t.on_line(setup.next().unwrap());
        t.on_line(setup.next().unwrap());
        t.start_turn("work");

        // Image-only steer warns and does not send an empty `_session/steer`.
        let img_only = t.steer_with("  ", vec![("image/png".into(), "AA==".into())]);
        assert!(sends(&img_only).is_empty());
        assert!(matches!(
            events(&img_only)[..],
            [HarnessEvent::Notice {
                level: NoticeLevel::Warning,
                ..
            }]
        ));

        // Text + image warns about the image and still sends the text.
        let both = t.steer_with("focus on tests", vec![("image/png".into(), "AA==".into())]);
        assert_eq!(sends(&both).len(), 1);
        assert_eq!(sends(&both)[0]["method"], "_session/steer");
        assert_eq!(sends(&both)[0]["params"]["message"], "focus on tests");
        assert!(events(&both).iter().any(|e| matches!(
            e,
            HarnessEvent::Notice {
                level: NoticeLevel::Warning,
                ..
            }
        )));

        // An error reply to `_session/steer` emits a warning without ending the turn.
        let err = t.on_line(
            r#"{"jsonrpc":"2.0","id":4,"error":{"code":-32603,"message":"steer rejected"}}"#,
        );
        assert!(events(&err).iter().any(|e| matches!(
            e,
            HarnessEvent::Notice {
                level: NoticeLevel::Warning,
                text,
            } if text.contains("couldn't steer")
        )));
        assert!(
            !events(&err)
                .iter()
                .any(|e| matches!(e, HarnessEvent::TurnCompleted { .. }))
        );
        assert_eq!(t.active_prompt, Some(3));
    }

    #[test]
    fn antigravity_invoke_subagent_is_subagent_kind_and_stays_open_with_receipt() {
        let mut t = antigravity_translator();
        t.initialize();
        t.start_turn("spawn helpers");
        t.on_line(r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentCapabilities":{},"agentInfo":{"name":"Antigravity ACP Server","version":"1.5.25"}}}"#);
        t.on_line(r#"{"jsonrpc":"2.0","id":2,"result":{"sessionId":"S"}}"#);
        let notices = t.take_subagent_notices();
        assert!(notices.iter().any(|n| matches!(
            n,
            SubagentNotice::SessionReady { session_id, resumed: false } if session_id == "S"
        )));

        let start = t.on_line(&update(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "call_sub1",
            "name": "invoke_subagent",
            "status": "in_progress",
            "kind": "other",
            "title": "Run invoke_subagent",
            "rawInput": {
                "Role": "Obsidian Dragon Artist",
                "Prompt": "Render the icon",
                "TypeName": "image-generator"
            }
        })));
        assert!(events(&start).iter().any(|e| matches!(
            e,
            HarnessEvent::ItemStarted {
                native_id,
                body: ItemBody::ToolCall {
                    tool,
                    tool_kind: ToolKind::Subagent,
                    title,
                    ..
                },
                parent: None,
            } if native_id == "call_sub1" && tool == "Agent" && title == "Obsidian Dragon Artist"
        )));
        assert_eq!(
            t.take_subagent_notices(),
            vec![SubagentNotice::Launched {
                tool_call_id: "call_sub1".into(),
                role: "Obsidian Dragon Artist".into(),
                prompt: "Render the icon".into(),
            }]
        );

        // Immediate ACP completion becomes a launch receipt (`ToolOutput`),
        // keeping the subagent item open until its transcript finishes.
        let launch_done = t.on_line(&update(json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "call_sub1",
            "name": "invoke_subagent",
            "status": "completed",
            "kind": "other",
            "title": "Run invoke_subagent",
            "rawInput": {
                "Role": "Obsidian Dragon Artist",
                "Prompt": "Render the icon",
                "TypeName": "image-generator"
            }
        })));
        assert!(events(&launch_done).iter().any(|e| matches!(
            e,
            HarnessEvent::ToolOutput {
                native_id,
                result: ToolResult { output, is_error: false, .. },
            } if native_id == "call_sub1" && output == "Async agent launched"
        )));
        assert!(
            !events(&launch_done)
                .iter()
                .any(|e| matches!(e, HarnessEvent::ItemCompleted { .. })),
            "launch completion must not close the subagent card early"
        );

        // `send_message` and `manage_subagents` emit watcher notices.
        t.on_line(&update(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "call_msg",
            "name": "send_message",
            "status": "completed",
            "kind": "other",
            "rawInput": {"Recipient": "conv-1", "Message": "retry"}
        })));
        t.on_line(&update(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "call_kill",
            "name": "manage_subagents",
            "status": "completed",
            "kind": "other",
            "rawInput": {"Action": "kill", "ConversationIds": ["conv-1"]}
        })));
        assert_eq!(
            t.take_subagent_notices(),
            vec![
                SubagentNotice::SentMessage {
                    recipient: "conv-1".into(),
                },
                SubagentNotice::Killed {
                    conversation_ids: Some(vec!["conv-1".into()]),
                },
            ]
        );
    }
}

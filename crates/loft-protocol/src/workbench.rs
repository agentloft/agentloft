//! Workbench wire types: file system, diffs, terminals and client calls.

use crate::ids::{ItemId, ProjectId, TerminalId, ThreadId, TurnId};
use base64::Engine as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Raw bytes, base64-encoded on the wire.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Bytes(pub Vec<u8>);

impl Serialize for Bytes {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&base64::engine::general_purpose::STANDARD.encode(&self.0))
    }
}

impl<'de> Deserialize<'de> for Bytes {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        base64::engine::general_purpose::STANDARD
            .decode(s.as_bytes())
            .map(Bytes)
            .map_err(serde::de::Error::custom)
    }
}

impl From<Vec<u8>> for Bytes {
    fn from(v: Vec<u8>) -> Self {
        Self(v)
    }
}

/// Where a relative path is resolved. Paths can never escape the root.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(tag = "kind", content = "id", rename_all = "snake_case")]
pub enum FsRoot {
    Project(ProjectId),
    /// The thread's working directory (repo root or its worktree).
    Thread(ThreadId),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DirEntry {
    pub name: String,
    /// Relative to the root, `/`-separated.
    pub rel_path: String,
    pub is_dir: bool,
    pub size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FileContent {
    pub rel_path: String,
    pub abs_path: String,
    pub size: u64,
    /// Heuristic: contains NUL bytes in the first 8 KiB.
    pub binary: bool,
    /// The file goes on after `bytes`: one answer holds only so much. Ask
    /// again from `offset + bytes.len()` for the rest.
    pub truncated: bool,
    /// Where in the file `bytes` starts. A daemon from before reads could
    /// start anywhere always answers from 0, and says so here.
    #[serde(default, skip_serializing_if = "crate::is_zero")]
    pub offset: u64,
    pub bytes: Bytes,
}

/// Which more of a thread to send (`Request::ThreadItems`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ItemsPage {
    /// Everything one subagent did: the steps of the call `of`.
    Steps { of: ItemId },
    /// The turns before the item at `ordinal` (whole turns, a page's worth),
    /// as a snapshot carries them.
    Before { ordinal: u64 },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", content = "turn", rename_all = "snake_case")]
pub enum DiffScope {
    /// Uncommitted changes in the thread's working tree vs `HEAD`.
    WorkingTree,
    /// Changes made during the last finished turn.
    LastTurn,
    /// Everything since the thread's first turn started.
    Thread,
    /// What one turn changed (from its checkpoints).
    Turn(TurnId),
    /// Everything not on the remote yet: from where the branch left its
    /// upstream (else origin's default branch) to the working tree.
    Origin,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DiffResult {
    pub scope: DiffScope,
    /// Unified diff text (`git diff` format).
    pub patch: String,
    pub files: Vec<DiffFileStat>,
    /// Why there is no diff (not a git repo, no checkpoints yet, …).
    pub note: Option<String>,
    /// What it was compared with, when that is a branch (`origin/main`).
    #[serde(default)]
    pub base: Option<String>,
    /// Files whose changes are too large to show: `patch` has their
    /// headers only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub omitted: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DiffFileStat {
    pub path: String,
    pub added: u32,
    pub removed: u32,
    pub binary: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TerminalInfo {
    pub id: TerminalId,
    /// The reattach key it was opened with, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    pub cwd: String,
    pub shell: String,
    pub cols: u16,
    pub rows: u16,
    pub exited: Option<i32>,
}

/// A command a project runs often (`[[actions]]` in its
/// `.agentloft/config.toml`): a button on its threads and a palette entry.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProjectAction {
    /// What it is called ("Dev"); a project's actions are told apart by it.
    pub name: String,
    /// Typed into a shell in the thread's folder.
    pub command: String,
    /// A Lucide icon name, if the project chose one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    /// A page to show in the browser panel once the command has started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview_url: Option<String>,
}

/// The reattach key (`Request::TerminalOpen`) of the terminal a thread
/// runs the action called `name` in: one per action, so running it again
/// finds the shell it has. `thread_key` is the thread's own terminal key.
pub fn action_terminal_key(thread_key: &str, name: &str) -> String {
    format!("{thread_key}{ACTION_KEY_MARK}{name}")
}

/// The action's name, if `key` is one of [`action_terminal_key`]'s.
pub fn action_of_terminal_key(key: &str) -> Option<&str> {
    key.split_once(ACTION_KEY_MARK).map(|(_, name)| name)
}

const ACTION_KEY_MARK: &str = "#run:";

/// How much of a thread `ReadThread` returns.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ReadDetail {
    /// User requests and final answers only.
    #[default]
    Summary,
    /// Plus tool calls (titles and short output).
    Full,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bytes_round_trip_as_base64() {
        let b = Bytes(vec![0, 159, 146, 150, b'h']);
        let json = serde_json::to_string(&b).unwrap();
        assert_eq!(json, "\"AJ+Slmg=\"");
        assert_eq!(serde_json::from_str::<Bytes>(&json).unwrap(), b);
    }

    #[test]
    fn diff_scope_shape() {
        assert_eq!(
            serde_json::to_string(&DiffScope::LastTurn).unwrap(),
            r#"{"kind":"last_turn"}"#
        );
        assert_eq!(
            serde_json::to_string(&DiffScope::Turn(TurnId("t1".into()))).unwrap(),
            r#"{"kind":"turn","turn":"t1"}"#
        );
    }

    #[test]
    fn an_actions_terminal_key_carries_its_name() {
        let key = action_terminal_key("thread:abc", "Dev server");
        // Under the thread's own key, so it is listed, and closed, with it.
        assert!(key.starts_with("thread:abc#"));
        assert_eq!(action_of_terminal_key(&key), Some("Dev server"));
        assert_eq!(action_of_terminal_key("thread:abc"), None);
        assert_eq!(action_of_terminal_key("thread:abc#2"), None);
    }

    #[test]
    fn a_terminal_is_opened_with_or_without_a_command() {
        use crate::Request;
        // As clients before `command` wrote it.
        let old = r#"{"op":"terminal_open","root":{"kind":"thread","id":"t"},"cols":80,"rows":24}"#;
        let Request::TerminalOpen { command, key, .. } = serde_json::from_str(old).unwrap() else {
            panic!()
        };
        assert_eq!((command, key), (None, None));
        let with = Request::TerminalOpen {
            root: FsRoot::Thread(ThreadId("t".into())),
            cols: 80,
            rows: 24,
            key: Some(action_terminal_key("thread:t", "Dev")),
            command: Some("npm run dev".into()),
        };
        let json = serde_json::to_string(&with).unwrap();
        assert!(json.contains(r#""command":"npm run dev""#), "{json}");
        assert_eq!(serde_json::from_str::<Request>(&json).unwrap(), with);
    }

    #[test]
    fn an_action_leaves_out_what_it_has_not() {
        let action = ProjectAction {
            name: "Test".into(),
            command: "npm test".into(),
            icon: None,
            preview_url: None,
        };
        let json = serde_json::to_string(&action).unwrap();
        assert_eq!(json, r#"{"name":"Test","command":"npm test"}"#);
        assert_eq!(
            serde_json::from_str::<ProjectAction>(&json).unwrap(),
            action
        );
    }
}

/// A model a harness offers (Codex `model/list`, Claude's `initialize`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ModelInfo {
    /// What to pass as the thread's model.
    pub id: String,
    pub display_name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub is_default: bool,
    /// The concrete model an alias stands for (`opus` → `claude-opus-5-5`),
    /// so a thread reporting either matches.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_id: Option<String>,
    /// Reasoning efforts the model accepts, lowest first; empty = none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub efforts: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_effort: Option<String>,
}

/// Whether a harness's CLI is installed (Settings → Agents, onboarding).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HarnessStatus {
    pub installed: bool,
    #[serde(default)]
    pub path: Option<String>,
    /// `--version` output, first line.
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    /// A newer release than the installed one, from the channel the CLI was
    /// installed from (npm, Homebrew, Claude Code's own installer). `None`
    /// when it's up to date or that can't be told.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update: Option<HarnessUpdate>,
    /// Authentication / sign-in status for this agent CLI.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<HarnessAuth>,
}

/// Sign-in state for an agent CLI (Settings → Agents).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HarnessAuth {
    pub signed_in: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    /// Shell command that signs the user in (run in a terminal when clicked).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login_command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

/// A newer release of an agent's CLI (`Request::UpdateHarness` installs it).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HarnessUpdate {
    /// `0.170.0`.
    pub version: String,
    /// What updating runs (`npm install -g @openai/codex@latest`); `None`
    /// when the install's package manager isn't one Agentloft can drive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
}

/// A file uploaded with a message (stored by the daemon): an image, or any
/// other file (a PDF, a document, a video) the agent is given the path of.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Attachment {
    pub name: String,
    /// `image/png`, `image/jpeg`, `image/gif` or `image/webp` for a picture
    /// (`IMAGE_MIMES`); anything else is a file.
    pub mime: String,
    #[serde(default)]
    pub data: Bytes,
    /// A file already on the daemon's disk (local desktop sessions only;
    /// remote sessions may not set this). When set, `data` is ignored and
    /// the daemon validates the path directly without copying the file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

/// An action on a single file in a thread's git working tree.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum GitFileActionKind {
    Stage,
    Unstage,
    Discard,
}

/// A TCP port a thread's terminal or workspace process is listening on.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ListeningPort {
    pub port: u16,
    pub pid: u32,
    pub process: String,
    pub url: String,
}

/// Where a saved prompt template lives.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PromptScope {
    Project,
    User,
}

/// A reusable prompt template stored as Markdown under
/// `<project>/.agentloft/prompts/<id>.md` or `<home>/prompts/<id>.md`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PromptTemplate {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub body: String,
    pub scope: PromptScope,
}

/// Detailed status of a single CI check on a pull request.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PullRequestCheckDetail {
    pub name: String,
    pub state: crate::ChecksState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow: Option<String>,
    /// Tail of the failed job log when available (capped for prompt injection).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_log: Option<String>,
}

/// A review comment or discussion thread on a pull request.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PullRequestReviewComment {
    pub id: String,
    pub author: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    pub body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "crate::is_false")]
    pub resolved: bool,
}

/// Detailed PR inspection returned by `Request::PullRequestDetails`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PullRequestDetails {
    pub pr: crate::PullRequest,
    #[serde(default)]
    pub checks: Vec<PullRequestCheckDetail>,
    #[serde(default)]
    pub comments: Vec<PullRequestReviewComment>,
}

/// A GitHub issue returned by `Request::ListIssues`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GitHubIssue {
    pub number: u64,
    pub title: String,
    #[serde(default)]
    pub body: String,
    pub url: String,
    #[serde(default)]
    pub author: String,
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default)]
    pub state: String,
}

/// Kind of agent context file discovered by `Request::InspectWorkspaceContext`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ContextFileKind {
    Rule,
    Skill,
    Config,
}

/// A rule file (`AGENTS.md`, `CLAUDE.md`, …), `SKILL.md` skill, or config file.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ContextFile {
    pub name: String,
    /// Display path or relative path when inside the project.
    pub rel_path: String,
    /// Absolute path on disk (for opening in the viewer).
    pub abs_path: String,
    #[serde(default)]
    pub description: String,
    pub kind: ContextFileKind,
    pub scope: PromptScope,
    pub exists: bool,
    #[serde(default)]
    pub size: u64,
}

/// An MCP server entry discovered in project or user agent configs (values redacted).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct McpServerSummary {
    pub name: String,
    /// Where it was configured (e.g. `.mcp.json`, `~/.claude.json`, `~/.codex/config.toml`).
    pub source: String,
    /// `stdio` or `http` / `sse`.
    pub transport: String,
    /// Executable command or server URL.
    pub target: String,
    /// Configured environment variable names (values are never returned).
    #[serde(default)]
    pub env_keys: Vec<String>,
    pub scope: PromptScope,
}

/// Snapshot of rules, skills, and MCP servers for a project and user home.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceContext {
    #[serde(default)]
    pub rules: Vec<ContextFile>,
    #[serde(default)]
    pub skills: Vec<ContextFile>,
    #[serde(default)]
    pub mcp_servers: Vec<McpServerSummary>,
}

/// A verification gate declared under `[[verify]]` in `.agentloft/config.toml`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VerifyCheckSpec {
    pub name: String,
    pub command: String,
}

/// Outcome of running a single `[[verify]]` check on a thread's working tree.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VerifyCheckResult {
    pub name: String,
    pub command: String,
    pub passed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub output: String,
    #[serde(default)]
    pub duration_ms: u64,
}

/// What changed in one release of Agentloft.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReleaseNotes {
    pub version: String,
    /// `2026-12-26`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
    /// The release's page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Markdown; none for a release that doesn't say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changes: Option<String>,
}

/// Latest Agentloft release check (`Request::CheckAppUpdate`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct AppUpdateInfo {
    pub current: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default)]
    pub update_available: bool,
    /// The releases newer than this one, newest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<ReleaseNotes>,
    /// What changed in the release that is running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_notes: Option<ReleaseNotes>,
    /// Bytes to download, when `Request::DownloadAppUpdate` can fetch the
    /// latest release for the daemon's computer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub download_size: Option<u64>,
    /// The latest release is downloaded and checked already.
    #[serde(default)]
    pub downloaded: bool,
    /// Bytes downloaded so far while `Request::DownloadAppUpdate` is running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub downloaded_bytes: Option<u64>,
}

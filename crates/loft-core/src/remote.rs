//! What a remote session (a browser signed in to web access) may ask for
//! (ADR-0016).
//!
//! Local clients reach the daemon over its Unix socket, as the user who owns
//! the data home, and may do everything. A remote session is held to an
//! allow-list: it gets what the web UI needs, and nothing that would let it
//! widen its own reach — no daemon shutdown, no web-access management, no
//! agent binary paths, launch arguments or environment, and no file outside
//! the places Agentloft already works in.
//!
//! This is hygiene, not a sandbox: a signed-in session can still ask an
//! agent to run commands, which is the point of the product. The limits keep
//! a stolen session from becoming something more permanent or wider than
//! that.

use crate::{Core, CoreResult, expand_tilde, internal};
use loft_protocol::{
    ErrorBody, ErrorCode, FileContent, FsRoot, ItemBody, ItemStatus, Request, Response, ThreadId,
    ToolKind, Topic,
};
use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

/// The switches a remote session's limits depend on (`[web]` in config).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RemotePolicy {
    /// Terminals: a shell on the daemon's machine.
    pub allow_terminal: bool,
    /// The daemon's browser: pages loaded on its machine.
    pub allow_browser: bool,
}

fn forbidden(what: &str) -> ErrorBody {
    ErrorBody::new(
        ErrorCode::Forbidden,
        format!("{what} isn't available in the browser. Use the desktop app."),
    )
}

/// A terminal asked for by a session that isn't given one (`[web]
/// allow_terminal`).
fn terminals_off() -> ErrorBody {
    ErrorBody::new(
        ErrorCode::Forbidden,
        "Terminals are off for browsers. Turn them on in the desktop app: Settings ▸ Web access.",
    )
}

/// The daemon's browser asked for by a session that isn't given it (`[web]
/// allow_browser`).
fn browser_off() -> ErrorBody {
    ErrorBody::new(
        ErrorCode::Forbidden,
        "The browser panel is off here. Turn it on in the desktop app: Settings ▸ Web access.",
    )
}

/// Settings a remote session may change. Everything else — where agent
/// binaries live, their arguments and environment, project folders, web
/// access itself — stays with the desktop app.
fn remote_may_set(key: &str) -> bool {
    let parts: Vec<&str> = key.split('.').collect();
    match parts.as_slice() {
        ["ui", ..] | ["worktrees", _] | ["titles", _] | ["threads", _] | ["voice", _] => true,
        // How the browser tab behaves; not which program is run for it.
        ["browser", "search" | "home"] => true,
        ["harness", _, field] => matches!(
            *field,
            "enabled"
                | "default_model"
                | "default_effort"
                | "default_permission_mode"
                | "hidden_models"
        ),
        _ => false,
    }
}

/// Resolve `path` to where it really is, following symlinks, even when its
/// last components don't exist yet (a folder about to be created). `..` is
/// refused in the part that doesn't exist, where it can't be resolved.
fn real_path(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() {
        return None;
    }
    let mut existing = path.to_path_buf();
    let mut rest = Vec::new();
    loop {
        match loft_config::canonicalize(&existing) {
            Ok(real) => {
                let mut out = real;
                for part in rest.iter().rev() {
                    out.push(part);
                }
                return Some(out);
            }
            Err(_) => {
                let name = existing.file_name()?.to_owned();
                if !matches!(
                    Path::new(&name).components().next(),
                    Some(Component::Normal(_))
                ) {
                    return None;
                }
                rest.push(name);
                if !existing.pop() {
                    return None;
                }
            }
        }
    }
}

/// Undo `%XX` escapes in a `file://` URL path (leaving `+` literal).
fn percent_decode_path(value: &str) -> Option<String> {
    if !value.contains('%') {
        return Some(value.to_owned());
    }
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Strip `file://` (decoding `%XX` escapes when present) from a path or URL,
/// and the slash a URL has before a Windows drive.
fn strip_file_url(raw: &str) -> std::borrow::Cow<'_, str> {
    use std::borrow::Cow;
    let Some(rest) = raw.strip_prefix("file://") else {
        return Cow::Borrowed(loft_config::drop_drive_slash(raw));
    };
    let rest = loft_config::drop_drive_slash(rest);
    percent_decode_path(rest).map_or(Cow::Borrowed(rest), Cow::Owned)
}

/// Where a trailing `:12` or `:12:5` line suffix starts.
fn line_suffix(path: &str) -> Option<usize> {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let (head, last) = path.rsplit_once(':')?;
    if !digits(last) {
        return None;
    }
    match head.rsplit_once(':') {
        Some((prefix, line)) if digits(line) => Some(prefix.len()),
        _ => Some(head.len()),
    }
}

/// Whether `target` looks like a local path or `file://` URL rather than a
/// web, mail, data or fragment link.
fn is_local_target(target: &str) -> bool {
    let target = target.trim();
    if target.is_empty() || target.starts_with('#') || target.starts_with("data:") {
        return false;
    }
    if target.starts_with("file://") {
        return true;
    }
    !target.contains("://") && !target.to_ascii_lowercase().starts_with("mailto:")
}

/// Local file/image targets referenced by Markdown links/images (`[…](target)`,
/// `![…](target)`) or `<img src="target">` tags in an assistant message,
/// skipping fenced code blocks and inline code spans.
fn markdown_local_targets(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut in_fence = false;
    for line in text.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        let mut rest = line;
        let mut in_code = false;
        while !rest.is_empty() {
            if rest.starts_with('`') {
                in_code = !in_code;
                rest = &rest[1..];
                continue;
            }
            if !in_code && rest.starts_with("](") {
                let after = &rest[2..];
                let dest = if let Some(inner) = after.strip_prefix('<') {
                    inner.find(">)").map(|end| (&inner[..end], end + 4))
                } else {
                    after.find(')').map(|end| {
                        let raw = after[..end].trim();
                        let target = raw.split_whitespace().next().unwrap_or("");
                        (target, end + 3)
                    })
                };
                if let Some((target, advance)) = dest {
                    if is_local_target(target) {
                        out.push(target.to_owned());
                    }
                    rest = &rest[advance..];
                    continue;
                }
            }
            if !in_code
                && rest.len() >= 4
                && rest[..4].eq_ignore_ascii_case("<img")
                && let Some(close) = rest.find('>')
            {
                let tag = &rest[..close + 1];
                let lower = tag.to_ascii_lowercase();
                if let Some(at) = lower.find(" src=") {
                    let val = &tag[at + 5..];
                    if let Some(quote) = val.chars().next().filter(|c| *c == '"' || *c == '\'')
                        && let Some(end) = val[1..].find(quote)
                    {
                        let target = &val[1..1 + end];
                        if is_local_target(target) {
                            out.push(target.to_owned());
                        }
                    }
                }
                rest = &rest[close + 1..];
                continue;
            }
            let ch = rest.chars().next().expect("non-empty");
            rest = &rest[ch.len_utf8()..];
        }
    }
    out
}

/// Resolve a file path referenced in a thread item to its canonical path on
/// disk, refusing `..` components and non-files.
fn resolve_referenced_file(raw: &str, cwd: &str) -> Option<PathBuf> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let decoded = strip_file_url(raw);
    let no_frag = decoded
        .split_once('#')
        .map_or(decoded.as_ref(), |(head, _)| head);
    let try_one = |candidate: &str| -> Option<PathBuf> {
        let mut full = expand_tilde(candidate);
        if !full.is_absolute() {
            if cwd.is_empty() {
                return None;
            }
            full = Path::new(cwd).join(full);
        }
        if full.components().any(|c| matches!(c, Component::ParentDir)) {
            return None;
        }
        let real = loft_config::canonicalize(&full).ok()?;
        std::fs::metadata(&real)
            .is_ok_and(|m| m.is_file())
            .then_some(real)
    };
    try_one(no_frag).or_else(|| {
        let at = line_suffix(no_frag)?;
        try_one(&no_frag[..at])
    })
}

/// `path` resolved (symlinks and all), if it lands inside one of `roots`.
pub(crate) fn confine(path: &Path, roots: &[PathBuf]) -> Option<PathBuf> {
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return None;
    }
    let real = real_path(path)?;
    roots
        .iter()
        .filter_map(|root| loft_config::canonicalize(root).ok())
        .any(|root| real.starts_with(&root))
        .then_some(real)
}

impl Core {
    fn home_dir(&self) -> Option<PathBuf> {
        self.opts()
            .config_file
            .as_ref()
            .and_then(|f| f.parent())
            .map(Path::to_path_buf)
    }

    /// Folders Agentloft works in: every project and every thread's folder
    /// (worktrees included).
    fn work_roots(&self) -> CoreResult<Vec<PathBuf>> {
        let (projects, threads) = self.with_store(|s| Ok((s.projects()?, s.threads()?)))?;
        let mut roots: Vec<PathBuf> = projects
            .into_iter()
            .map(|p| PathBuf::from(p.root_path))
            .collect();
        roots.extend(
            threads
                .into_iter()
                .filter(|t| !t.cwd.is_empty())
                .map(|t| PathBuf::from(t.cwd)),
        );
        Ok(roots)
    }

    /// Where a remote session may read files by path: the work folders, plus
    /// the attachments and icons Agentloft keeps.
    fn readable_roots(&self) -> CoreResult<Vec<PathBuf>> {
        let mut roots = self.work_roots()?;
        roots.push(self.opts().attachments_dir.clone());
        if let Some(home) = self.home_dir() {
            roots.push(home.join("icons"));
        }
        Ok(roots)
    }

    /// Where a remote session may add, create or clone projects: the folder
    /// new projects go in, and the projects folder if the user set one.
    fn project_parents(&self) -> Vec<PathBuf> {
        let config = self.config();
        let mut parents = vec![self.opts().projects_dir.clone()];
        for dir in [&config.projects.new_dir, &config.projects.base_dir] {
            if let Some(dir) = dir.as_deref().map(str::trim).filter(|d| !d.is_empty()) {
                parents.push(expand_tilde(dir));
            }
        }
        parents
    }

    /// Files explicitly referenced by `thread_id`'s own timeline items:
    /// attachments, tool images, completed file-read tool calls, and
    /// links/images in assistant messages (never raw user message text).
    ///
    /// This lets remote/browser sessions display screenshots and artifacts
    /// an agent wrote outside a project folder (e.g. `~/.gemini/.../brain/`
    /// or `/tmp/`) without opening arbitrary disk reads.
    fn thread_referenced_files(&self, thread_id: &ThreadId) -> HashSet<PathBuf> {
        let Ok((Some(thread), items)) =
            self.with_store(|s| Ok((s.thread(thread_id)?, s.items(thread_id)?)))
        else {
            return HashSet::new();
        };
        let cwd = thread.cwd;
        let mut out = HashSet::new();
        let mut record = |raw: &str| {
            if let Some(real) = resolve_referenced_file(raw, &cwd) {
                out.insert(real);
            }
        };
        for item in &items {
            match &item.body {
                // Safe: `check_remote` blocks remote sessions from setting
                // `Attachment.path`, so paths outside `attachments_dir` only
                // come from a local desktop session or the daemon.
                ItemBody::UserMessage { attachments, .. } => {
                    for a in attachments {
                        record(&a.path);
                    }
                }
                ItemBody::ToolCall {
                    tool_kind,
                    input,
                    images,
                    is_error,
                    ..
                } => {
                    for a in images {
                        record(&a.path);
                    }
                    if *tool_kind == ToolKind::FileRead
                        && item.status == ItemStatus::Completed
                        && !*is_error
                    {
                        for key in ["file_path", "path", "Path", "notebook_path"] {
                            if let Some(p) = input.get(key).and_then(|v| v.as_str()) {
                                record(p);
                            }
                        }
                    }
                }
                ItemBody::AssistantMessage { text } => {
                    for target in markdown_local_targets(text) {
                        record(&target);
                    }
                }
                _ => {}
            }
        }
        out
    }

    /// A file by its path on this machine (`Request::ReadPath`). With
    /// `confined`, only inside [`Core::readable_roots`] or explicitly
    /// referenced by `thread_id`'s own items.
    pub(crate) fn read_path(
        &self,
        path: &str,
        thread_id: Option<&ThreadId>,
        confined: bool,
        offset: u64,
    ) -> CoreResult<FileContent> {
        let roots = if confined {
            Some(self.readable_roots()?)
        } else {
            None
        };
        let mut referenced = None;
        let full = self
            .file_at(path, thread_id, roots.as_deref(), &mut referenced)
            .ok_or_else(|| ErrorBody::new(ErrorCode::NotFound, "no such file"))?;
        self.read_file_at(&full, path, offset)
    }

    /// Where the file `path` names is, if it is one: `~`, `file://` and
    /// paths relative to the thread's folder allowed; inside `roots` (or
    /// explicitly referenced by `thread_id`'s items) only, when `roots` is
    /// given. One answer for "outside" and "missing": a remote session
    /// can't probe which files exist elsewhere.
    fn file_at(
        &self,
        path: &str,
        thread_id: Option<&ThreadId>,
        roots: Option<&[PathBuf]>,
        referenced: &mut Option<HashSet<PathBuf>>,
    ) -> Option<PathBuf> {
        let given = strip_file_url(path);
        let mut full = expand_tilde(&given);
        if !full.is_absolute() {
            let thread = thread_id?;
            full = self
                .root_dir(&FsRoot::Thread(thread.clone()))
                .ok()?
                .join(full);
        }
        let full = match roots {
            Some(roots) => match confine(&full, roots) {
                Some(real) => real,
                None => {
                    let thread = thread_id?;
                    if full.components().any(|c| matches!(c, Component::ParentDir)) {
                        return None;
                    }
                    let real = loft_config::canonicalize(&full).ok()?;
                    let allowed =
                        referenced.get_or_insert_with(|| self.thread_referenced_files(thread));
                    if !allowed.contains(&real) {
                        return None;
                    }
                    real
                }
            },
            None => full,
        };
        std::fs::metadata(&full)
            .is_ok_and(|m| m.is_file())
            .then_some(full)
    }

    /// Resolve a file to preview in the daemon's browser as a `file://` URL.
    /// With `confined`, paths outside `root` (absolute or `~`) must stay
    /// inside [`Core::readable_roots`] or be referenced by the thread.
    pub(crate) fn preview_file_url(
        &self,
        root: &FsRoot,
        rel_path: &str,
        confined: bool,
    ) -> CoreResult<(ThreadId, String)> {
        let thread_id = match root {
            FsRoot::Thread(id) => Some(id.clone()),
            FsRoot::Project(_) => None,
        };
        let anywhere = std::path::Path::new(loft_config::drop_drive_slash(rel_path)).is_absolute()
            || rel_path.starts_with("~/")
            || rel_path.starts_with("file://");
        let full = if anywhere {
            let roots = if confined {
                Some(self.readable_roots()?)
            } else {
                None
            };
            let mut referenced = None;
            self.file_at(
                rel_path,
                thread_id.as_ref(),
                roots.as_deref(),
                &mut referenced,
            )
            .ok_or_else(|| ErrorBody::new(ErrorCode::NotFound, "no such file"))?
        } else {
            let (_, path) = self.resolve(root, rel_path)?;
            let meta = std::fs::metadata(&path)
                .map_err(|e| ErrorBody::new(ErrorCode::NotFound, format!("{rel_path}: {e}")))?;
            if !meta.is_file() {
                return Err(ErrorBody::new(
                    ErrorCode::BadRequest,
                    format!("{rel_path} is not a file"),
                ));
            }
            path
        };
        let path = loft_config::canonicalize(&full).unwrap_or(full);
        let url = url::Url::from_file_path(&path)
            .map_err(|()| ErrorBody::new(ErrorCode::BadRequest, "That isn't a file path."))?
            .to_string();
        Ok((thread_id.unwrap_or_else(|| ThreadId(String::new())), url))
    }

    /// Open a chromeless preview page for a local file.
    pub(crate) async fn open_file_preview(
        self: &Arc<Self>,
        root: FsRoot,
        rel_path: String,
        width: u32,
        height: u32,
        scale: f32,
        confined: bool,
    ) -> CoreResult<loft_protocol::PageInfo> {
        let core = self.clone();
        let (thread_id, url) =
            tokio::task::spawn_blocking(move || core.preview_file_url(&root, &rel_path, confined))
                .await
                .map_err(internal)??;
        let (profile, executable) = self.browser_setup()?;
        self.pages
            .open_preview(
                thread_id,
                &url,
                width,
                height,
                scale,
                executable.as_deref(),
                &profile,
                self.bus.clone(),
            )
            .await
    }

    /// The file a browser session may stream (a video in the web client):
    /// `path` as for `ReadPath`, inside the folders such a session may
    /// read. `None` for "outside" and "missing" alike.
    pub fn file_for_remote(&self, path: &str) -> Option<PathBuf> {
        let roots = self.readable_roots().ok()?;
        let mut referenced = None;
        self.file_at(path, None, Some(&roots), &mut referenced)
    }

    /// `Request::FilesExist`: which of `paths` are files (see
    /// [`Core::file_at`]).
    pub(crate) fn files_exist(
        &self,
        paths: &[String],
        thread_id: Option<&ThreadId>,
        confined: bool,
    ) -> Vec<bool> {
        let roots = if confined {
            match self.readable_roots() {
                Ok(roots) => Some(roots),
                Err(_) => return vec![false; paths.len()],
            }
        } else {
            None
        };
        let mut referenced = None;
        paths
            .iter()
            .take(loft_protocol::MAX_FILES_EXIST)
            .map(|p| {
                self.file_at(p, thread_id, roots.as_deref(), &mut referenced)
                    .is_some()
            })
            .chain(std::iter::repeat(false))
            .take(paths.len())
            .collect()
    }

    /// Refuse what a remote session may not ask for; `Ok` means "go on".
    fn check_remote(&self, req: &Request, policy: &RemotePolicy) -> CoreResult<()> {
        let inside = |path: &str, roots: &[PathBuf], what: &str| -> CoreResult<()> {
            confine(&expand_tilde(path), roots)
                .map(|_| ())
                .ok_or_else(|| forbidden(what))
        };
        match req {
            // Thread and conversation work: the product itself.
            Request::Ping
            | Request::CreateChat { .. }
            | Request::CreateThread { .. }
            | Request::Dequeue { .. }
            | Request::MoveQueued { .. }
            | Request::SendQueued { .. }
            | Request::ResumeAtReset { .. }
            | Request::Interrupt { .. }
            | Request::AgentInfo { .. }
            | Request::PlanLimits { .. }
            | Request::StopSubagent { .. }
            | Request::RespondRequest { .. }
            | Request::SubmitSecret { .. }
            | Request::SetPermissionMode { .. }
            | Request::SetModel { .. }
            | Request::SetEffort { .. }
            | Request::SetThreadHarness { .. }
            | Request::SetThreadWorkspace { .. }
            | Request::ListBranches { .. }
            | Request::MergeThread { .. }
            | Request::ForkThread { .. }
            | Request::RevertTurn { .. }
            | Request::RetryTurn { .. }
            | Request::RenameThread { .. }
            | Request::AskOnce { .. }
            | Request::SetDraft { .. }
            | Request::UnarchiveThread { .. }
            | Request::CreatePullRequest { .. }
            | Request::RefreshPullRequest { .. }
            | Request::PullRequestDetails { .. }
            | Request::ListIssues { .. }
            | Request::GitFileAction { .. }
            | Request::GitApplyPatch { .. }
            | Request::ListVerifyChecks { .. }
            | Request::CheckAppUpdate { .. }
            | Request::ListPorts { .. }
            | Request::ListPrompts { .. }
            | Request::SavePrompt { .. }
            | Request::DeletePrompt { .. }
            | Request::ArchiveThread { .. }
            | Request::DeleteThread { .. }
            | Request::CleanUpWorktree { .. }
            | Request::RestoreBranch { .. }
            | Request::WorktreeLeftovers
            | Request::RemoveWorktreeLeftovers { .. }
            | Request::SearchThreads { .. }
            | Request::UsageReport { .. }
            // Automations start threads, as a browser can itself.
            | Request::ListAutomations
            | Request::SaveAutomation { .. }
            | Request::SetAutomationEnabled { .. }
            | Request::DeleteAutomation { .. }
            | Request::RunAutomation { .. }
            // Projects that already exist.
            | Request::RenameProject { .. }
            | Request::SetProjectDefaults { .. }
            | Request::RemoveProject { .. }
            | Request::GitHubLogin
            // Reads scoped to a project or thread folder by `FsRoot`.
            | Request::ListDir { .. }
            | Request::ReadFile { .. }
            | Request::WriteFile { .. }
            | Request::InspectWorkspaceContext { .. }
            | Request::FindFiles { .. }
            | Request::GetDiff { .. }
            | Request::ThreadItems { .. }
            // Confined in `handle_remote`.
            | Request::ReadPath { .. }
            | Request::FilesExist { .. }
            // The settings files (secrets hidden in `handle_remote`), shared
            // UI state, and icons the daemon finds itself.
            | Request::UiFiles { .. }
            | Request::PutUiState { .. }
            | Request::DeleteTheme { .. }
            | Request::ProjectIcon { .. }
            // What a project's config names; running one opens a terminal,
            // which is asked for below.
            | Request::ProjectActions { .. }
            // Settings: read (secrets hidden) and the harmless keys.
            | Request::GetSettings
            | Request::SaveTheme { .. }
            | Request::ReloadConfig
            | Request::ProbeHarness { .. }
            | Request::ListModels { .. }
            // Dictation from a browser is transcribed here, by models
            // fetched here, as on this computer.
            | Request::VoiceStatus
            | Request::VoiceDownload { .. }
            | Request::VoiceCancelDownload { .. }
            | Request::VoiceRemoveModel { .. }
            | Request::VoiceTranscribe { .. }
            | Request::VoiceCleanup { .. }
            | Request::VoiceUnload
            | Request::VoiceLiveStart { .. }
            | Request::VoiceLiveFeed { .. }
            | Request::VoiceLiveFinish { .. }
            | Request::VoiceLiveCancel { .. } => Ok(()),

            Request::SendMessage { attachments, .. }
            | Request::Steer { attachments, .. }
            | Request::Enqueue { attachments, .. } => {
                if attachments.iter().any(|a| a.path.is_some()) {
                    Err(forbidden("Attaching a file by path"))
                } else {
                    Ok(())
                }
            }

            Request::ChangeSetting { key, .. } => {
                if remote_may_set(key) {
                    Ok(())
                } else {
                    Err(forbidden(&format!("Changing `{key}`")))
                }
            }

            // New projects only where projects are kept.
            Request::AddProject { path, .. } => {
                inside(path, &self.project_parents(), "Adding a folder from elsewhere")
            }
            Request::CreateProject { parent, .. } => match parent {
                Some(parent) => inside(
                    parent,
                    &self.project_parents(),
                    "Creating a project elsewhere",
                ),
                None => Ok(()),
            },
            Request::CloneProject { parent, .. } => {
                inside(parent, &self.project_parents(), "Cloning elsewhere")
            }
            // An icon is copied into Agentloft's home and then readable:
            // only from the project's own folder.
            Request::SetProjectIcon { project_id, icon } => match icon.as_deref().map(str::trim) {
                None | Some("") => Ok(()),
                Some(icon) => {
                    let root = self.root_dir(&FsRoot::Project(project_id.clone()))?;
                    inside(icon, &[root], "An icon from outside the project")
                }
            },
            // Starts the agent's CLI in `cwd`.
            Request::ListCommands { cwd, .. } => {
                inside(cwd, &self.work_roots()?, "Listing commands there")
            }

            Request::TerminalOpen { .. }
            | Request::TerminalInput { .. }
            | Request::TerminalResize { .. }
            | Request::TerminalClose { .. }
            | Request::ListTerminals { .. }
            | Request::RunVerify { .. } => {
                if policy.allow_terminal {
                    Ok(())
                } else {
                    Err(terminals_off())
                }
            }

            // A view is a page that can reach nothing: it comes with the
            // thread it is in, whether or not the browser is on.
            Request::ViewOpen { .. } | Request::ViewTheme { .. } => Ok(()),
            Request::PageInput { id, .. }
            | Request::PageResize { id, .. }
            | Request::PageSelection { id }
                if self.pages.is_view(id) =>
            {
                Ok(())
            }
            // Only an agent's own bridge says what an agent showed.
            Request::ShowView { .. } => Err(forbidden("Showing a view")),
            // A browser is shown the daemon's own page of a view, which
            // keeps what the view remembers itself.
            Request::ViewState { .. } | Request::ViewKeep { .. } => {
                Err(forbidden("Keeping a view's state"))
            }

            // Installing takes a path on the daemon's computer.
            Request::DeviceApp {
                app: loft_protocol::DeviceApp::Install { .. },
                ..
            } => Err(forbidden("Installing apps on a device")),
            // A simulator or emulator shows and runs things on the daemon's
            // computer, as its browser does: the same permission.
            Request::DeviceList
            | Request::DeviceBoot { .. }
            | Request::DeviceShutdown { .. }
            | Request::DeviceInput { .. }
            | Request::DeviceCapture { .. }
            | Request::DeviceApp { .. }
            | Request::DeviceSet { .. }
            | Request::DeviceSettings { .. }
            | Request::PageOpen { .. }
            | Request::PageOpenFile { .. }
            | Request::PageList { .. }
            | Request::PageNavigate { .. }
            | Request::PageInput { .. }
            | Request::PageResize { .. }
            | Request::PageSelection { .. }
            | Request::PageClose { .. }
            | Request::PageZoom { .. }
            | Request::PageEmulate { .. }
            | Request::PageClearData { .. }
            | Request::PageCapture { .. }
            | Request::PageAnnotate { .. }
            | Request::PageUnpin { .. }
            // A person at the browser finishing what the agent handed them.
            | Request::PageHandoffDone { .. } => {
                if policy.allow_browser {
                    Ok(())
                } else {
                    Err(browser_off())
                }
            }

            Request::Shutdown { .. } => Err(forbidden("Stopping Agentloft")),
            // Runs a package manager on the daemon's computer.
            Request::UpdateHarness { .. } => Err(forbidden("Updating an agent")),
            Request::DownloadAppUpdate { .. } => Err(forbidden("Updating Agentloft")),
            Request::WebStatus
            | Request::WebRotateToken
            | Request::WebRevokeSession { .. }
            | Request::WebRevokeAllSessions
            | Request::WebLinkStart
            | Request::WebLinkCancel
            | Request::WebUnlink
            | Request::WebSync => Err(forbidden("Managing web access")),
            // Agent-facing requests (the Agentloft MCP server); the UI
            // doesn't use them.
            Request::BrowserCall { .. }
            | Request::SpawnThread { .. }
            | Request::ListProjects
            | Request::ThreadOutcome { .. }
            | Request::ListThreads { .. }
            | Request::ReadThread { .. }
            | Request::AgentApproval { .. }
            | Request::RequestSecret { .. }
            | Request::DeleteSecret { .. } => Err(forbidden("That request")),
        }
    }

    /// [`Core::handle`] for a remote session.
    pub async fn handle_remote(
        self: &Arc<Self>,
        req: Request,
        policy: &RemotePolicy,
    ) -> CoreResult<Response> {
        self.check_remote(&req, policy)?;
        match req {
            Request::ReadPath {
                path,
                thread_id,
                offset,
            } => {
                let core = self.clone();
                let file = tokio::task::spawn_blocking(move || {
                    core.read_path(&path, thread_id.as_ref(), true, offset)
                })
                .await
                .map_err(internal)??;
                Ok(Response::File { file })
            }
            Request::FilesExist { paths, thread_id } => {
                let core = self.clone();
                let files = tokio::task::spawn_blocking(move || {
                    core.files_exist(&paths, thread_id.as_ref(), true)
                })
                .await
                .map_err(internal)?;
                Ok(Response::FilesExist { files })
            }
            Request::GetSettings => self
                .handle(Request::GetSettings)
                .await
                .map(redact_settings_response),
            Request::UiFiles { known } => Ok(Response::UiFiles {
                files: self.ui_files(known.as_deref(), true)?.map(Box::new),
            }),
            Request::PageOpenFile {
                root,
                rel_path,
                width,
                height,
                scale,
            } => {
                let page = self
                    .open_file_preview(root, rel_path, width, height, scale, true)
                    .await?;
                Ok(Response::Page { page })
            }
            other => self.handle(other).await,
        }
    }

    /// [`Core::handle_inline`] for a remote session.
    pub fn handle_inline_remote(
        &self,
        req: &Request,
        policy: &RemotePolicy,
    ) -> Option<CoreResult<Response>> {
        match req {
            Request::TerminalInput { .. }
            | Request::TerminalResize { .. }
            | Request::PageInput { .. } => Some(match self.check_remote(req, policy) {
                Ok(()) => self.handle_inline(req)?,
                Err(e) => Err(e),
            }),
            _ => None,
        }
    }

    /// Whether a remote session may subscribe to `topic`.
    pub fn check_remote_topic(&self, topic: &Topic, policy: &RemotePolicy) -> CoreResult<()> {
        match topic {
            Topic::Workspace | Topic::Thread(_) => Ok(()),
            Topic::Terminal(_) if policy.allow_terminal => Ok(()),
            Topic::Terminal(_) => Err(terminals_off()),
            Topic::Page(id) if policy.allow_browser || self.pages.is_view(id) => Ok(()),
            Topic::Page(_) => Err(browser_off()),
            Topic::Devices | Topic::Device(_) if policy.allow_browser => Ok(()),
            Topic::Devices | Topic::Device(_) => Err(browser_off()),
        }
    }
}

/// Settings as a remote session sees them: agents' environment variables
/// (often API keys) are named but not shown, and web access is left out.
fn redact_settings_response(response: Response) -> Response {
    let Response::Json { value } = response else {
        return response;
    };
    Response::Json {
        value: redact_settings(value),
    }
}

/// `GetSettings`'s answer as a browser session or an agent sees it.
pub fn redact_settings(mut value: serde_json::Value) -> serde_json::Value {
    if let Some(current) = value.get_mut("current").and_then(|c| c.as_object_mut()) {
        current.remove("web");
        if let Some(agents) = current.get_mut("harness").and_then(|h| h.as_object_mut()) {
            for (key, agent) in agents.iter_mut() {
                if key == "acp"
                    && let Some(list) = agent.as_array_mut()
                {
                    for custom in list.iter_mut() {
                        if let Some(env) = custom.get_mut("env").and_then(|e| e.as_object_mut()) {
                            for v in env.values_mut() {
                                *v = serde_json::Value::String("•••".into());
                            }
                        }
                    }
                    continue;
                }
                if let Some(env) = agent.get_mut("env").and_then(|e| e.as_object_mut()) {
                    for v in env.values_mut() {
                        *v = serde_json::Value::String("•••".into());
                    }
                }
                if let Some(args) = agent.get_mut("extra_args").and_then(|e| e.as_array_mut()) {
                    for v in args.iter_mut() {
                        *v = serde_json::Value::String("•••".into());
                    }
                }
            }
        }
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CoreOptions;
    use loft_harness::fake::FakeHarness;
    use loft_protocol::{HarnessId, ProjectId};
    use loft_store::Store;

    struct Fixture {
        core: Arc<Core>,
        dir: tempfile::TempDir,
        project: PathBuf,
        project_id: ProjectId,
    }

    /// A home with a config file, one project (`<tmp>/work/app`) and one
    /// thread in it.
    async fn fixture() -> (Fixture, ThreadId) {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let project = dir.path().join("work/app");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(
            home.join("config.toml"),
            "[harness.claude]\nextra_args = [\"--key\", \"sk-secret\"]\nenv = { ANTHROPIC_API_KEY = \"sk-secret\" }\n\n[web]\nenabled = true\n",
        )
        .unwrap();
        let core = Core::new(
            Store::open(&dir.path().join("db.sqlite")).unwrap(),
            vec![Arc::new(FakeHarness)],
            CoreOptions {
                config_file: Some(home.join("config.toml")),
                attachments_dir: home.join("attachments"),
                projects_dir: home.join("projects"),
                secrets_dir: home.join("run/secrets"),
                ..Default::default()
            },
        );
        let Response::Project { project: p } = core
            .handle(Request::AddProject {
                path: project.to_string_lossy().into_owned(),
                name: None,
            })
            .await
            .unwrap()
        else {
            panic!()
        };
        let Response::Thread { thread } = core
            .handle(Request::CreateThread {
                project_id: p.id.clone(),
                harness: HarnessId(HarnessId::FAKE.into()),
                title: None,
            })
            .await
            .unwrap()
        else {
            panic!()
        };
        (
            Fixture {
                core,
                dir,
                project,
                project_id: p.id,
            },
            thread.id,
        )
    }

    const WEB: RemotePolicy = RemotePolicy {
        allow_terminal: false,
        allow_browser: false,
    };

    async fn remote(f: &Fixture, req: Request) -> CoreResult<Response> {
        f.core.handle_remote(req, &WEB).await
    }

    fn is_forbidden<T: std::fmt::Debug>(r: &CoreResult<T>) -> bool {
        matches!(r, Err(e) if e.code == ErrorCode::Forbidden)
    }

    fn read(path: impl Into<String>, thread_id: Option<&ThreadId>) -> Request {
        Request::ReadPath {
            path: path.into(),
            thread_id: thread_id.cloned(),
            offset: 0,
        }
    }

    #[test]
    fn a_windows_path_or_url_has_no_slash_before_its_drive() {
        assert_eq!(strip_file_url("file:///C:/me/a%20b.png"), "C:/me/a b.png");
        assert_eq!(strip_file_url("/C:/me/a.png"), "C:/me/a.png");
        assert_eq!(strip_file_url("file:///tmp/a.png"), "/tmp/a.png");
        assert_eq!(strip_file_url("/tmp/a.png"), "/tmp/a.png");
    }

    #[tokio::test]
    async fn which_paths_are_files_is_answered_inside_work_folders_only() {
        let (f, thread) = fixture().await;
        std::fs::write(f.project.join("reel.mp4"), b"mp4").unwrap();
        std::fs::create_dir_all(f.project.join("sub")).unwrap();
        let secret = f.dir.path().join("secret.txt");
        std::fs::write(&secret, b"hunter2").unwrap();
        let abs = f.project.join("reel.mp4").to_string_lossy().into_owned();
        let paths = vec![
            abs,
            "reel.mp4".to_owned(),
            "sub".to_owned(),
            "missing.txt".to_owned(),
            secret.to_string_lossy().into_owned(),
        ];
        let ask = |paths: Vec<String>| Request::FilesExist {
            paths,
            thread_id: Some(thread.clone()),
        };
        // A browser session: the secret outside the work folders reads as
        // missing; a folder isn't a file.
        let Response::FilesExist { files } = remote(&f, ask(paths.clone())).await.unwrap() else {
            panic!()
        };
        assert_eq!(files, [true, true, false, false, false]);
        // This computer's own app sees every file.
        let Response::FilesExist { files } = f.core.handle(ask(paths)).await.unwrap() else {
            panic!()
        };
        assert_eq!(files, [true, true, false, false, true]);
        // Too many: the rest are "no", one answer per path all the same.
        let many = vec!["reel.mp4".to_owned(); loft_protocol::MAX_FILES_EXIST + 3];
        let Response::FilesExist { files } = remote(&f, ask(many)).await.unwrap() else {
            panic!()
        };
        assert_eq!(files.len(), loft_protocol::MAX_FILES_EXIST + 3);
        assert!(!files[loft_protocol::MAX_FILES_EXIST]);
    }

    #[tokio::test]
    async fn reads_stay_inside_work_folders_and_agentloft_files() {
        let (f, thread) = fixture().await;
        std::fs::write(f.project.join("logo.png"), b"png").unwrap();
        let attachments = f.dir.path().join("home/attachments");
        std::fs::create_dir_all(&attachments).unwrap();
        std::fs::write(attachments.join("shot.png"), b"shot").unwrap();
        let secret = f.dir.path().join("secret.txt");
        std::fs::write(&secret, b"hunter2").unwrap();

        // Inside the project: absolute, and relative to the thread's folder.
        let abs = f.project.join("logo.png").to_string_lossy().into_owned();
        for req in [read(&abs, None), read("logo.png", Some(&thread))] {
            let Response::File { file } = remote(&f, req).await.unwrap() else {
                panic!()
            };
            assert_eq!(file.bytes.0, b"png");
        }
        // Agentloft's attachments.
        let shot = attachments.join("shot.png").to_string_lossy().into_owned();
        assert!(
            remote(&f, read(format!("file://{shot}"), None))
                .await
                .is_ok()
        );

        // Outside: refused, and indistinguishable from a missing file.
        let outside = remote(&f, read(secret.to_string_lossy(), None))
            .await
            .unwrap_err();
        let missing = remote(&f, read("/nonexistent/x.png", None))
            .await
            .unwrap_err();
        assert_eq!(outside, missing);
        assert_eq!(outside.code, ErrorCode::NotFound);
        for path in ["/etc/passwd", "/etc/hosts", "~/.ssh/id_ed25519"] {
            assert!(remote(&f, read(path, None)).await.is_err(), "{path}");
        }
        // The home's own secrets aren't in a readable folder.
        let config = f.dir.path().join("home/config.toml");
        assert!(
            remote(&f, read(config.to_string_lossy(), None))
                .await
                .is_err()
        );

        // A local client isn't confined.
        assert!(
            f.core
                .handle(read(secret.to_string_lossy(), None))
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn dot_dot_and_symlinks_cannot_escape() {
        let (f, thread) = fixture().await;
        let secret = f.dir.path().join("secret.txt");
        std::fs::write(&secret, b"hunter2").unwrap();

        // `..` out of the project, absolute or relative.
        let dotted = format!("{}/../../secret.txt", f.project.display());
        assert!(remote(&f, read(dotted, None)).await.is_err());
        assert!(
            remote(&f, read("../../secret.txt", Some(&thread)))
                .await
                .is_err()
        );
        // Even `..` that would land back inside is refused.
        std::fs::create_dir_all(f.project.join("sub")).unwrap();
        std::fs::write(f.project.join("ok.txt"), b"ok").unwrap();
        let back_inside = format!("{}/sub/../ok.txt", f.project.display());
        assert!(remote(&f, read(back_inside, None)).await.is_err());

        #[cfg(unix)]
        {
            // A symlink inside the project pointing out of it.
            std::os::unix::fs::symlink(&secret, f.project.join("link.txt")).unwrap();
            let link = f.project.join("link.txt").to_string_lossy().into_owned();
            assert!(remote(&f, read(&link, None)).await.is_err());
            assert!(remote(&f, read("link.txt", Some(&thread))).await.is_err());
            // A symlinked directory, likewise.
            std::os::unix::fs::symlink(f.dir.path(), f.project.join("up")).unwrap();
            let via_dir = f
                .project
                .join("up/secret.txt")
                .to_string_lossy()
                .into_owned();
            assert!(remote(&f, read(via_dir, None)).await.is_err());
            // A symlink that stays inside is fine.
            std::os::unix::fs::symlink(f.project.join("ok.txt"), f.project.join("alias.txt"))
                .unwrap();
            let alias = f.project.join("alias.txt").to_string_lossy().into_owned();
            assert!(remote(&f, read(alias, None)).await.is_ok());
        }
    }

    #[tokio::test]
    async fn projects_only_where_projects_are_kept() {
        let (f, _) = fixture().await;
        let elsewhere = f.dir.path().join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        let add = |path: &Path| Request::AddProject {
            path: path.to_string_lossy().into_owned(),
            name: None,
        };
        assert!(is_forbidden(&remote(&f, add(&elsewhere)).await));
        assert!(is_forbidden(&remote(&f, add(Path::new("/"))).await));
        assert!(is_forbidden(
            &remote(
                &f,
                Request::CloneProject {
                    parent: elsewhere.to_string_lossy().into_owned(),
                    source: "https://example.com/x.git".into(),
                    github: false,
                }
            )
            .await
        ));
        assert!(is_forbidden(
            &remote(
                &f,
                Request::CreateProject {
                    parent: Some(elsewhere.to_string_lossy().into_owned()),
                    name: "x".into(),
                    github: false,
                }
            )
            .await
        ));

        // Under the folder new projects go in: allowed.
        let kept = f.dir.path().join("home/projects/mine");
        std::fs::create_dir_all(&kept).unwrap();
        assert!(remote(&f, add(&kept)).await.is_ok());
        // …but not by climbing out of it.
        let climbing = f.dir.path().join("home/projects/../../elsewhere");
        assert!(is_forbidden(&remote(&f, add(&climbing)).await));
    }

    #[tokio::test]
    async fn icons_and_commands_are_confined_too() {
        let (f, _) = fixture().await;
        let secret = f.dir.path().join("secret.png");
        std::fs::write(&secret, b"x").unwrap();
        let icon = |path: Option<String>| Request::SetProjectIcon {
            project_id: f.project_id.clone(),
            icon: path,
        };
        assert!(is_forbidden(
            &remote(&f, icon(Some(secret.to_string_lossy().into_owned()))).await
        ));
        std::fs::write(f.project.join("icon.png"), b"\x89PNG\r\n\x1a\n").unwrap();
        let own = f.project.join("icon.png").to_string_lossy().into_owned();
        assert!(remote(&f, icon(Some(own))).await.is_ok());
        assert!(remote(&f, icon(None)).await.is_ok());

        assert!(is_forbidden(
            &remote(
                &f,
                Request::ListCommands {
                    harness: HarnessId(HarnessId::FAKE.into()),
                    cwd: "/".into(),
                }
            )
            .await
        ));
    }

    #[tokio::test]
    async fn remote_sessions_cannot_attach_files_by_path() {
        let (f, thread_id) = fixture().await;
        let secret = f.dir.path().join("secret.mp4");
        std::fs::write(&secret, b"mp4").unwrap();
        let att = loft_protocol::Attachment {
            name: "secret.mp4".into(),
            mime: "video/mp4".into(),
            data: Default::default(),
            path: Some(secret.to_string_lossy().into_owned()),
        };
        for req in [
            Request::SendMessage {
                thread_id: thread_id.clone(),
                text: String::new(),
                attachments: vec![att.clone()],
            },
            Request::Steer {
                thread_id: thread_id.clone(),
                text: String::new(),
                attachments: vec![att.clone()],
            },
            Request::Enqueue {
                thread_id,
                text: String::new(),
                attachments: vec![att],
            },
        ] {
            assert!(is_forbidden(&remote(&f, req).await));
        }
    }

    #[tokio::test]
    async fn settings_are_limited_and_secrets_hidden() {
        let (f, _) = fixture().await;
        let set = |key: &str, value: serde_json::Value| Request::ChangeSetting {
            key: key.into(),
            value,
            from: None,
        };
        for key in [
            "harness.claude.path",
            "harness.codex.extra_args",
            "harness.claude.env",
            "projects.base_dir",
            "projects.new_dir",
            "web.enabled",
            "web.allow_insecure_remote",
            "web.bind",
            // Which program the daemon runs as its browser.
            "browser.executable",
        ] {
            let r = remote(&f, set(key, serde_json::json!("x"))).await;
            assert!(is_forbidden(&r), "{key}: {r:?}");
        }
        assert!(
            remote(&f, set("ui.theme", serde_json::json!("dark")))
                .await
                .is_ok()
        );
        // How the browser tab behaves is the viewer's to choose.
        for (key, value) in [
            ("browser.search", "google"),
            ("browser.home", "https://example.com"),
        ] {
            let r = remote(&f, set(key, serde_json::json!(value))).await;
            assert!(r.is_ok(), "{key}: {r:?}");
        }
        assert_eq!(
            f.core.config().browser.search_template(),
            "https://www.google.com/search?q={}"
        );
        // The desktop app may say which browser to run.
        let local = f
            .core
            .handle(set("browser.executable", serde_json::json!("/opt/chrome")))
            .await;
        assert!(local.is_ok(), "{local:?}");
        assert_eq!(
            f.core.config().browser.executable.as_deref(),
            Some("/opt/chrome")
        );
        assert!(
            remote(
                &f,
                set("harness.claude.default_model", serde_json::json!("opus"))
            )
            .await
            .is_ok()
        );

        let Response::Json { value } = remote(&f, Request::GetSettings).await.unwrap() else {
            panic!()
        };
        let text = value.to_string();
        assert!(!text.contains("sk-secret"), "{text}");
        assert!(text.contains("ANTHROPIC_API_KEY"));
        assert!(value["current"].get("web").is_none());
        // A local client sees its own settings as they are.
        let Response::Json { value } = f.core.handle(Request::GetSettings).await.unwrap() else {
            panic!()
        };
        assert!(value.to_string().contains("sk-secret"));
    }

    #[tokio::test]
    async fn settings_files_reach_the_browser_without_secrets() {
        let (f, _) = fixture().await;
        let home = f.dir.path().join("home");
        std::fs::create_dir_all(home.join("themes")).unwrap();
        std::fs::write(home.join("themes/mine.toml"), "name = \"Mine\"\n").unwrap();

        let Response::UiFiles { files: Some(files) } =
            remote(&f, Request::UiFiles { known: None }).await.unwrap()
        else {
            panic!()
        };
        assert!(!files.config_toml.contains("sk-secret"));
        assert!(files.config_toml.contains("ANTHROPIC_API_KEY"));
        assert!(!files.config_toml.contains("[web]"));
        assert_eq!(files.themes.len(), 1);
        assert_eq!(files.themes[0].name, "mine");
        assert_eq!(std::path::Path::new(&files.home), home);
        assert!(files.sidebar.is_none());

        // Unchanged since: nothing is sent again.
        let again = remote(
            &f,
            Request::UiFiles {
                known: Some(files.stamp.clone()),
            },
        )
        .await
        .unwrap();
        assert_eq!(again, Response::UiFiles { files: None });

        // Sidebar state is saved, and shows up as a change.
        let put = |name: &str, json: &str| Request::PutUiState {
            name: name.into(),
            json: json.into(),
        };
        remote(&f, put("sidebar", "{\"collapsed\":[]}"))
            .await
            .unwrap();
        let Response::UiFiles { files: Some(after) } = remote(
            &f,
            Request::UiFiles {
                known: Some(files.stamp),
            },
        )
        .await
        .unwrap() else {
            panic!()
        };
        assert_eq!(after.sidebar.as_deref(), Some("{\"collapsed\":[]}"));
        // Only the named state, only JSON, only so much of it.
        assert!(remote(&f, put("../config", "{}")).await.is_err());
        assert!(remote(&f, put("session", "{}")).await.is_err());
        assert!(remote(&f, put("sidebar", "not json")).await.is_err());
        let huge = format!("\"{}\"", "x".repeat(300 * 1024));
        assert!(remote(&f, put("sidebar", &huge)).await.is_err());

        // A local client gets the config as it is.
        let Response::UiFiles { files: Some(local) } = f
            .core
            .handle(Request::UiFiles { known: None })
            .await
            .unwrap()
        else {
            panic!()
        };
        assert!(local.config_toml.contains("sk-secret"));
    }

    #[tokio::test]
    async fn themes_are_deleted_by_name_only() {
        let (f, _) = fixture().await;
        let home = f.dir.path().join("home");
        std::fs::create_dir_all(home.join("themes")).unwrap();
        std::fs::write(home.join("themes/mine.toml"), "name = \"Mine\"\n").unwrap();
        let delete = |id: &str| Request::DeleteTheme { id: id.into() };
        for id in [
            "custom:../config",
            "custom:../../secret",
            "custom:mine/../../config",
            "custom:",
            "/etc/passwd",
            "custom:Mine.toml",
        ] {
            assert!(remote(&f, delete(id)).await.is_err(), "{id}");
        }
        assert!(home.join("config.toml").exists());
        assert!(remote(&f, delete("custom:mine")).await.is_ok());
        assert!(!home.join("themes/mine.toml").exists());
        assert!(
            remote(&f, delete("custom:mine")).await.is_err(),
            "already gone"
        );
    }

    #[tokio::test]
    async fn a_projects_icon_is_found_by_the_daemon() {
        let (f, _) = fixture().await;
        let icon = |id: &ProjectId| Request::ProjectIcon {
            project_id: id.clone(),
        };
        let none = remote(&f, icon(&f.project_id)).await.unwrap_err();
        assert_eq!(none.code, ErrorCode::NotFound);
        // Named as an icon but not one: not served.
        std::fs::write(f.project.join("favicon.png"), b"png!").unwrap();
        assert!(remote(&f, icon(&f.project_id)).await.is_err());
        let png = b"\x89PNG\r\n\x1a\nrest";
        std::fs::write(f.project.join("favicon.png"), png).unwrap();
        let Response::File { file } = remote(&f, icon(&f.project_id)).await.unwrap() else {
            panic!()
        };
        assert_eq!(file.bytes.0, png);
        assert!(remote(&f, icon(&ProjectId::new())).await.is_err());
    }

    #[tokio::test]
    async fn a_projects_actions_are_read_from_its_config_each_time() {
        async fn of(f: &Fixture, id: &ProjectId) -> CoreResult<Vec<loft_protocol::ProjectAction>> {
            let req = Request::ProjectActions {
                project_id: id.clone(),
            };
            match remote(f, req).await? {
                Response::Actions { actions } => Ok(actions),
                other => panic!("{other:?}"),
            }
        }
        let (f, _) = fixture().await;
        // No config file: no actions.
        assert!(of(&f, &f.project_id).await.unwrap().is_empty());
        let file = f.project.join(".agentloft/config.toml");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(
            &file,
            "[[actions]]\nname = \"Dev\"\ncommand = \"npm run dev\"\nicon = \"play\"\n\
             preview_url = \"http://localhost:3000\"\n\n\
             [[actions]]\nname = \"Test\"\ncommand = \"npm test\"\n",
        )
        .unwrap();
        let found = of(&f, &f.project_id).await.unwrap();
        assert_eq!(
            found,
            vec![
                loft_protocol::ProjectAction {
                    name: "Dev".into(),
                    command: "npm run dev".into(),
                    icon: Some("play".into()),
                    preview_url: Some("http://localhost:3000".into()),
                },
                loft_protocol::ProjectAction {
                    name: "Test".into(),
                    command: "npm test".into(),
                    icon: None,
                    preview_url: None,
                },
            ]
        );
        // The file changed: so does the answer.
        std::fs::write(
            &file,
            "[[actions]]\nname = \"Lint\"\ncommand = \"npm run lint\"\n",
        )
        .unwrap();
        let found = of(&f, &f.project_id).await.unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "Lint");
        // One that doesn't parse: none, not an error.
        std::fs::write(&file, "[[actions]\n").unwrap();
        assert!(of(&f, &f.project_id).await.unwrap().is_empty());
        let unknown = of(&f, &ProjectId::new()).await.unwrap_err();
        assert_eq!(unknown.code, ErrorCode::NotFound);
    }

    #[tokio::test]
    async fn terminals_shutdown_and_management_are_refused() {
        let (f, thread) = fixture().await;
        let open = || Request::TerminalOpen {
            root: FsRoot::Thread(thread.clone()),
            cols: 80,
            rows: 24,
            key: None,
            command: Some("id".into()),
        };
        assert!(is_forbidden(&remote(&f, open()).await));
        let id = loft_protocol::TerminalId::new();
        let input = Request::TerminalInput {
            id: id.clone(),
            data: b"id\n".to_vec().into(),
        };
        assert!(is_forbidden(
            &f.core.handle_inline_remote(&input, &WEB).unwrap()
        ));
        assert!(
            f.core
                .check_remote_topic(&Topic::Terminal(id.clone()), &WEB)
                .is_err()
        );
        assert!(f.core.check_remote_topic(&Topic::Workspace, &WEB).is_ok());

        // Allowed once `[web] allow_terminal` is on.
        let with_terminal = RemotePolicy {
            allow_terminal: true,
            ..WEB
        };
        assert!(f.core.check_remote(&open(), &with_terminal).is_ok());
        assert!(
            f.core
                .check_remote_topic(&Topic::Terminal(id), &with_terminal)
                .is_ok()
        );

        for req in [
            Request::Shutdown {
                reason: loft_protocol::ShutdownReason::User,
            },
            Request::WebStatus,
            Request::WebRotateToken,
            Request::WebRevokeAllSessions,
            Request::WebRevokeSession { id: "x".into() },
            Request::WebLinkStart,
            Request::WebLinkCancel,
            Request::WebUnlink,
            Request::WebSync,
            Request::ListProjects,
            Request::ListThreads {
                query: None,
                project_id: None,
                from: None,
            },
            Request::AgentApproval {
                thread_id: ThreadId("t".into()),
                title: "remove a project".into(),
                reason: String::new(),
            },
            Request::RequestSecret {
                thread_id: ThreadId("t".into()),
                label: "pw".into(),
                reason: "why".into(),
                target: loft_protocol::SecretTarget::default(),
            },
            Request::DeleteSecret {
                path: "/tmp/secret-1".into(),
            },
        ] {
            let r = remote(&f, req.clone()).await;
            assert!(is_forbidden(&r), "{req:?}: {r:?}");
        }
        // Ordinary work goes through.
        assert!(remote(&f, Request::Ping).await.is_ok());
        assert!(
            remote(
                &f,
                Request::ListDir {
                    root: FsRoot::Thread(thread),
                    rel_path: String::new(),
                }
            )
            .await
            .is_ok()
        );
    }

    #[tokio::test]
    async fn a_remote_session_can_submit_secrets_but_cannot_read_secret_files() {
        let (f, thread) = fixture().await;
        let ask = f.core.handle(Request::RequestSecret {
            thread_id: thread.clone(),
            label: "SSH passphrase".into(),
            reason: "Unlock deploy key".into(),
            target: loft_protocol::SecretTarget::EphemeralFile { ttl_seconds: 120 },
        });
        let submit = async {
            // Wait until the secret request is open.
            let open_id = loop {
                if let loft_protocol::Snapshot::Thread { requests, .. } =
                    f.core.snapshot(&Topic::Thread(thread.clone())).unwrap()
                    && let Some(req) = requests
                        .into_iter()
                        .find(|r| r.status == loft_protocol::RequestStatus::Open)
                {
                    break req.id;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            };
            remote(
                &f,
                Request::SubmitSecret {
                    thread_id: thread.clone(),
                    request_id: open_id,
                    value: Some(loft_protocol::SecretString::new("mobile-submitted-pass")),
                },
            )
            .await
            .unwrap();
        };
        let (resp, _) = tokio::join!(ask, submit);
        let Response::Json { value } = resp.unwrap() else {
            panic!("expected Json");
        };
        let path = value["target"]["path"].as_str().unwrap().to_owned();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "mobile-submitted-pass"
        );

        // A remote browser session cannot read back the ephemeral secret file.
        let read_back = remote(
            &f,
            Request::ReadPath {
                path: path.clone(),
                thread_id: Some(thread.clone()),
                offset: 0,
            },
        )
        .await;
        assert!(
            read_back.is_err(),
            "remote session must not read ephemeral secrets: {read_back:?}"
        );

        f.core.handle(Request::DeleteSecret { path }).await.unwrap();
    }

    #[tokio::test]
    async fn the_daemons_browser_is_refused_unless_allowed() {
        let (f, thread) = fixture().await;
        let id = loft_protocol::PageId::new();
        let asks = || {
            [
                Request::PageOpen {
                    thread_id: thread.clone(),
                    url: Some("https://example.com".into()),
                    width: 800,
                    height: 600,
                    scale: 1.0,
                    tab: None,
                    new_tab: false,
                },
                Request::PageOpenFile {
                    root: FsRoot::Thread(thread.clone()),
                    rel_path: "index.html".into(),
                    width: 800,
                    height: 600,
                    scale: 1.0,
                },
                Request::PageNavigate {
                    id: id.clone(),
                    nav: loft_protocol::PageNav::Reload,
                },
                Request::PageInput {
                    id: id.clone(),
                    input: loft_protocol::PageInput::Text { text: "x".into() },
                },
                Request::PageResize {
                    id: id.clone(),
                    width: 800,
                    height: 600,
                    scale: 1.0,
                },
                Request::PageSelection { id: id.clone() },
                Request::PageClose { id: id.clone() },
            ]
        };
        for req in asks() {
            assert!(
                is_forbidden(&f.core.check_remote(&req, &WEB)),
                "{req:?} without the right"
            );
        }
        // Input takes the ordered path; the check is on it too.
        let typed = f.core.handle_inline_remote(&asks()[3], &WEB);
        assert!(matches!(&typed, Some(r) if is_forbidden(r)), "{typed:?}");
        assert!(
            f.core
                .check_remote_topic(&Topic::Page(id.clone()), &WEB)
                .is_err()
        );

        // A view comes with its thread: it may be opened with the browser
        // off (it can reach nothing). What an agent showed is for that
        // agent's own bridge to say, never a remote session.
        let view = |req: Request| f.core.check_remote(&req, &WEB);
        assert!(
            view(Request::ViewOpen {
                thread_id: thread.clone(),
                item_id: loft_protocol::ItemId::new(),
                width: 600,
                scale: 1.0,
                theme: Default::default(),
            })
            .is_ok()
        );
        assert!(
            view(Request::ViewTheme {
                id: id.clone(),
                theme: Default::default(),
            })
            .is_ok()
        );
        assert!(is_forbidden(&view(Request::ShowView {
            thread_id: thread.clone(),
            title: None,
            html: "<p>hi</p>".into(),
        })));

        // Allowed once `[web] allow_browser` is on. Nothing is open, so
        // what goes through finds no page, which is not "forbidden".
        let with_browser = RemotePolicy {
            allow_browser: true,
            ..WEB
        };
        for req in asks() {
            assert!(f.core.check_remote(&req, &with_browser).is_ok(), "{req:?}");
        }
        assert!(
            f.core
                .check_remote_topic(&Topic::Page(id.clone()), &with_browser)
                .is_ok()
        );
        let missing = f
            .core
            .handle_remote(Request::PageSelection { id: id.clone() }, &with_browser)
            .await;
        assert!(
            matches!(&missing, Err(e) if e.code == ErrorCode::NotFound),
            "{missing:?}"
        );
        // A terminal's right is not the browser's.
        let with_terminal = RemotePolicy {
            allow_terminal: true,
            ..WEB
        };
        assert!(is_forbidden(
            &f.core.check_remote(&asks()[0], &with_terminal)
        ));
    }

    #[test]
    fn real_path_handles_missing_tails() {
        let dir = tempfile::tempdir().unwrap();
        let base = loft_config::canonicalize(dir.path()).unwrap();
        assert_eq!(
            real_path(&dir.path().join("new/child")).unwrap(),
            base.join("new/child")
        );
        assert!(real_path(Path::new("relative/path")).is_none());
        assert!(confine(&dir.path().join("a/../b"), &[dir.path().to_path_buf()]).is_none());
        assert!(confine(&dir.path().join("a/b"), &[dir.path().to_path_buf()]).is_some());
        assert!(confine(dir.path(), &[dir.path().join("a")]).is_none());
    }

    #[tokio::test]
    async fn preview_file_url_scopes_relative_and_confined_paths() {
        let (f, thread) = fixture().await;
        let project_root = f.core.root_dir(&FsRoot::Thread(thread.clone())).unwrap();
        let inside = project_root.join("page.html");
        std::fs::write(&inside, "<h1>hi</h1>").unwrap();
        let outside_dir = tempfile::tempdir().unwrap();
        let outside = outside_dir.path().join("secret.html");
        std::fs::write(&outside, "<h1>nope</h1>").unwrap();

        let root = FsRoot::Thread(thread.clone());
        let (tid, url) = f.core.preview_file_url(&root, "page.html", true).unwrap();
        assert_eq!(tid, thread);
        assert!(
            url.starts_with("file://") && url.ends_with("/page.html"),
            "{url}"
        );

        // Escaping the root or naming a missing file is refused.
        assert!(
            f.core
                .preview_file_url(&root, "../secret.html", true)
                .is_err()
        );
        assert!(
            f.core
                .preview_file_url(&root, "missing.html", true)
                .is_err()
        );

        // Absolute path outside readable_roots: refused when confined (remote),
        // allowed locally.
        let outside_str = outside.to_string_lossy().into_owned();
        assert!(f.core.preview_file_url(&root, &outside_str, true).is_err());
        let (_, local_url) = f.core.preview_file_url(&root, &outside_str, false).unwrap();
        assert!(local_url.starts_with("file://") && local_url.ends_with("/secret.html"));
    }

    #[tokio::test]
    async fn thread_referenced_files_are_readable_remotely_without_widening_access() {
        use loft_protocol::{AttachmentRef, Item, ItemId, TurnId};
        let (f, thread) = fixture().await;
        // A second thread in the same project: files referenced in `thread`
        // must not become readable through `other_thread`.
        let Response::Thread {
            thread: other_thread,
        } = f
            .core
            .handle(Request::CreateThread {
                project_id: f.project_id.clone(),
                harness: HarnessId(HarnessId::FAKE.into()),
                title: Some("other".into()),
            })
            .await
            .unwrap()
        else {
            panic!()
        };

        // Outside every project/worktree/attachments folder (like an agent's
        // brain/scratch folder or `/tmp`).
        let brain = tempfile::tempdir().unwrap();
        let read_shot = brain.path().join("screen_now.png");
        let reply_shot = brain.path().join("game_screenshot.png");
        let space_dir = brain.path().join("Application Support");
        std::fs::create_dir_all(&space_dir).unwrap();
        let linked_log = space_dir.join("ultra_run.json");
        let attached_clip = brain.path().join("clip.mov");
        let sibling_secret = brain.path().join("secret.txt");
        let user_prompt_secret = brain.path().join("prompt_secret.txt");
        let failed_read_secret = brain.path().join("failed_read.png");
        for (path, bytes) in [
            (&read_shot, b"screen".as_slice()),
            (&reply_shot, b"game"),
            (&linked_log, b"{}"),
            (&attached_clip, b"mov"),
            (&sibling_secret, b"nope"),
            (&user_prompt_secret, b"nope2"),
            (&failed_read_secret, b"nope3"),
        ] {
            std::fs::write(path, bytes).unwrap();
        }

        let turn_id = TurnId::new();
        let make_item = |ordinal: u64, status: ItemStatus, body: ItemBody| Item {
            id: ItemId::new(),
            thread_id: thread.clone(),
            turn_id: Some(turn_id.clone()),
            ordinal,
            status,
            body,
            parent_id: None,
            started_at_ms: Some(0),
            updated_at_ms: 0,
        };
        let encoded_log = format!(
            "file://{}",
            linked_log.to_string_lossy().replace(' ', "%20")
        );
        let items = vec![
            make_item(
                1,
                ItemStatus::Completed,
                ItemBody::UserMessage {
                    // A stolen remote session can send arbitrary text; raw
                    // user message text must never unlock files outside roots.
                    text: format!(
                        "![sneak]({}) [also](file://{})",
                        user_prompt_secret.display(),
                        user_prompt_secret.display()
                    ),
                    // Stored attachments are daemon-validated (remote cannot
                    // set `Attachment.path`), so desktop-attached paths work.
                    attachments: vec![AttachmentRef {
                        name: "clip.mov".into(),
                        mime: "video/quicktime".into(),
                        path: attached_clip.to_string_lossy().into_owned(),
                    }],
                },
            ),
            make_item(
                2,
                ItemStatus::Completed,
                ItemBody::ToolCall {
                    tool: "Read".into(),
                    tool_kind: ToolKind::FileRead,
                    title: "Read screenshot".into(),
                    input: serde_json::json!({ "Path": read_shot.to_string_lossy() }),
                    output: Some("ok".into()),
                    is_error: false,
                    images: Vec::new(),
                },
            ),
            make_item(
                3,
                ItemStatus::Completed,
                ItemBody::ToolCall {
                    tool: "Read".into(),
                    tool_kind: ToolKind::FileRead,
                    title: "Failed read".into(),
                    input: serde_json::json!({ "Path": failed_read_secret.to_string_lossy() }),
                    output: Some("denied".into()),
                    is_error: true,
                    images: Vec::new(),
                },
            ),
            make_item(
                4,
                ItemStatus::Completed,
                ItemBody::AssistantMessage {
                    text: format!(
                        "![shot]({})\n\nSee [log]({encoded_log}).",
                        reply_shot.display()
                    ),
                },
            ),
        ];
        f.core
            .with_store(|s| {
                for item in &items {
                    s.snapshot_item(item)?;
                }
                Ok(())
            })
            .unwrap();

        // All four legitimately referenced files are readable for `thread`.
        for (path, expected) in [
            (
                read_shot.to_string_lossy().into_owned(),
                b"screen".as_slice(),
            ),
            (reply_shot.to_string_lossy().into_owned(), b"game"),
            (linked_log.to_string_lossy().into_owned(), b"{}"),
            (encoded_log.clone(), b"{}"),
            (attached_clip.to_string_lossy().into_owned(), b"mov"),
        ] {
            let Response::File { file } = remote(&f, read(&path, Some(&thread))).await.unwrap()
            else {
                panic!()
            };
            assert_eq!(file.bytes.0, expected, "{path}");
        }

        // Unreferenced sibling, user-text-only path, failed tool read, and
        // cross-thread / threadless requests remain refused as NotFound.
        for req in [
            read(sibling_secret.to_string_lossy(), Some(&thread)),
            read(user_prompt_secret.to_string_lossy(), Some(&thread)),
            read(failed_read_secret.to_string_lossy(), Some(&thread)),
            read(reply_shot.to_string_lossy(), Some(&other_thread.id)),
            read(reply_shot.to_string_lossy(), None),
            read(
                format!(
                    "{}/../{}",
                    brain.path().display(),
                    reply_shot.file_name().unwrap().to_string_lossy()
                ),
                Some(&thread),
            ),
        ] {
            let err = remote(&f, req).await.unwrap_err();
            assert_eq!(err.code, ErrorCode::NotFound);
        }
    }
}

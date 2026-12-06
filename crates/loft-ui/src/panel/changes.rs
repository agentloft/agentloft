//! Changes view: the diff of the last turn, the whole thread, or uncommitted
//! work, from git checkpoints (ADR-0008), rendered with gpui-kit's Diff.
//!
//! Supports inline line/range review comments (synced as composer chips),
//! mark-file-viewed tracking with auto-reset when a file's patch changes,
//! per-file Stage/Discard actions on uncommitted changes, change navigation,
//! and 1-click AI diff review.

use crate::press::ClaimsPress as _;
use crate::spinner::Spinner;
use crate::store::{AppStore, request_in};
use crate::theme::Palette;
use gpui_kit::assets::IconName;
use gpui_kit::component::diff::{
    Diff, DiffAnnotation, DiffDecoration, DiffFile, DiffHoverHighlight, DiffLinePosition,
    DiffLineRange, DiffMode, DiffSide, DiffState,
};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{Icon, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    AppContext as _, Context, Entity, EventEmitter, Focusable as _, FontWeight,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, div,
    prelude::FluentBuilder as _, px,
};
use loft_protocol::{
    DiffResult, DiffScope, FsRoot, GitFileActionKind, Request, Response, ThreadId,
    VerifyCheckResult,
};
use std::collections::{HashMap, HashSet};
use std::hash::{Hash as _, Hasher as _};

/// A review comment attached to a line or line range in a diff.
#[derive(Debug, Clone)]
pub struct DiffNote {
    pub id: u64,
    pub path: String,
    pub side: DiffSide,
    pub start_line: usize,
    pub end_line: usize,
    pub end_side: DiffSide,
    pub note: String,
}

impl DiffNote {
    pub fn location(&self) -> String {
        let side_tag = match (self.side, self.end_side) {
            (DiffSide::Original, DiffSide::Original) => " (old)",
            _ => "",
        };
        if self.start_line == self.end_line && self.side == self.end_side {
            format!("{}:{}{side_tag}", self.path, self.start_line)
        } else {
            let lo = self.start_line.min(self.end_line);
            let hi = self.start_line.max(self.end_line);
            format!("{}:{lo}–{hi}{side_tag}", self.path)
        }
    }

    pub fn chip_label(&self) -> String {
        let file = self.path.rsplit('/').next().unwrap_or(&self.path);
        if self.start_line == self.end_line {
            format!("{file}:{}", self.start_line)
        } else {
            let lo = self.start_line.min(self.end_line);
            let hi = self.start_line.max(self.end_line);
            format!("{file}:{lo}–{hi}")
        }
    }

    fn end_position(&self) -> DiffLinePosition {
        DiffLinePosition::new(self.path.clone(), self.end_side, self.end_line)
    }

    fn range(&self) -> DiffLineRange {
        DiffLineRange::new(self.path.clone(), self.side, self.start_line, self.end_line)
            .with_end_side(self.end_side)
    }
}

/// Format diff review comments into a structured prompt block for the agent.
pub fn diff_notes_block(notes: &[DiffNote]) -> String {
    let mut out = String::from("Diff review comments:");
    for (ix, n) in notes.iter().enumerate() {
        out.push_str(&format!("\n{}. `{}`: {}", ix + 1, n.location(), n.note));
    }
    out
}

/// What the changes panel emits up to the workbench panel / workspace.
pub enum ChangesEvent {
    AddNote(DiffNote),
    RemoveNote(u64),
    SendNotes,
    ReviewChanges {
        scope_label: String,
        files: Vec<String>,
    },
    /// Send a prompt directly to the thread (e.g. "Fix failed verification checks").
    SendPrompt(String),
    OpenFile(String),
}

#[derive(Debug, Clone)]
struct DiffHunk {
    id: usize,
    path: String,
    header: String,
    anchor_side: DiffSide,
    anchor_line: usize,
    patch: String,
}

#[derive(Default)]
struct VerifyPanel {
    open: bool,
    running: bool,
    results: Vec<VerifyCheckResult>,
    /// True once a run completed with zero configured `[[verify]]` checks.
    no_checks_configured: bool,
    error: Option<String>,
    expanded: HashSet<String>,
}

struct DraftComment {
    range: DiffLineRange,
    input: Entity<InputState>,
    _sub: Subscription,
}

pub struct ChangesView {
    store: Entity<AppStore>,
    thread_id: ThreadId,
    scope: DiffScope,
    loading: bool,
    result: Option<DiffResult>,
    error: Option<String>,
    diff: Option<Entity<DiffState>>,
    split: bool,
    /// A file to scroll to once the diff has loaded.
    reveal: Option<String>,
    /// Inline review comments currently queued for the thread's composer.
    notes: Vec<DiffNote>,
    next_note_id: u64,
    /// Open inline comment box anchored to a diff line/range.
    draft: Option<DraftComment>,
    /// Files marked as viewed, keyed by path -> hash of that file's patch hunk.
    /// If the file's diff changes on refresh, the viewed flag resets automatically.
    viewed: HashMap<String, u64>,
    /// Current per-file patch hashes for the loaded diff.
    file_hashes: HashMap<String, u64>,
    /// File path currently awaiting second click to confirm Discard.
    confirm_discard: Option<String>,
    /// Hunk id currently awaiting second click to confirm Discard hunk.
    confirm_discard_hunk: Option<usize>,
    /// Parsed single-hunk patches for the currently loaded diff.
    hunks: Vec<DiffHunk>,
    /// Project verification gates (`[[verify]]`) runner state.
    verify: VerifyPanel,
    /// Transient action error (e.g. git stage/discard failed).
    action_error: Option<String>,
}

impl EventEmitter<ChangesEvent> for ChangesView {}

impl ChangesView {
    pub fn new(store: Entity<AppStore>, thread_id: ThreadId, cx: &mut Context<Self>) -> Self {
        let mut this = Self {
            store,
            thread_id,
            scope: DiffScope::Origin,
            loading: false,
            result: None,
            error: None,
            diff: None,
            split: false,
            reveal: None,
            notes: Vec::new(),
            next_note_id: 1,
            draft: None,
            viewed: HashMap::new(),
            file_hashes: HashMap::new(),
            confirm_discard: None,
            confirm_discard_hunk: None,
            hunks: Vec::new(),
            verify: VerifyPanel::default(),
            action_error: None,
        };
        this.refresh(cx);
        this
    }

    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.loading = true;
        cx.notify();
        let body = Request::GetDiff {
            thread_id: self.thread_id.clone(),
            scope: self.scope.clone(),
            from: None,
        };
        request_in(&self.store, body, cx, |this, result, cx| {
            this.loading = false;
            match result {
                Ok(Response::Diff { diff }) => {
                    this.error = None;
                    this.action_error = None;
                    let hashes = per_file_hashes(&diff.patch);
                    // Drop viewed marks for files whose diff changed or vanished.
                    this.viewed
                        .retain(|path, old_hash| hashes.get(path) == Some(old_hash));
                    this.file_hashes = hashes;
                    this.hunks = parse_hunks(&diff.patch);
                    this.confirm_discard_hunk = None;
                    // Asked again after every turn, and most turns leave the
                    // diff as it was: the one showing stays then, with where
                    // it is scrolled to and what is folded in it.
                    let same = this
                        .result
                        .as_ref()
                        .is_some_and(|shown| shown.patch == diff.patch);
                    let diff_state = match this.diff.clone().filter(|_| same) {
                        Some(showing) => showing,
                        None => {
                            let files = DiffFile::parse(&diff.patch).unwrap_or_default();
                            let mode = if this.split {
                                DiffMode::Split
                            } else {
                                DiffMode::Unified
                            };
                            let viewed_paths: Vec<String> = this.viewed.keys().cloned().collect();
                            cx.new(|cx| {
                                let mut state = DiffState::new(files, cx).with_mode(mode);
                                for path in viewed_paths {
                                    state.set_file_collapsed(&path, true, cx);
                                }
                                state
                            })
                        }
                    };
                    if let Some(path) = this.reveal.take() {
                        diff_state.update(cx, |d, cx| d.scroll_to_file(&path, cx));
                    }
                    this.diff = Some(diff_state);
                    this.result = Some(diff);
                }
                Ok(other) => this.error = Some(format!("unexpected response: {other:?}")),
                Err(err) => this.error = Some(err.message),
            }
            cx.notify();
        });
    }

    /// Show what one turn changed, scrolled to `path` if set.
    pub fn show_turn(
        &mut self,
        turn_id: loft_protocol::TurnId,
        path: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let scope = DiffScope::Turn(turn_id);
        if self.scope == scope {
            if self.loading {
                self.reveal = path;
            } else if let (Some(path), Some(diff)) = (&path, &self.diff) {
                diff.update(cx, |d, cx| d.scroll_to_file(path, cx));
            }
            return;
        }
        self.reveal = path;
        self.scope = scope;
        self.refresh(cx);
    }

    /// Remove a review note (e.g. when its chip is dismissed in the composer).
    pub fn remove_note(&mut self, id: u64, cx: &mut Context<Self>) {
        let before = self.notes.len();
        self.notes.retain(|n| n.id != id);
        if self.notes.len() != before {
            cx.notify();
        }
    }

    /// Clear all inline review notes (called after the composer sends them).
    pub fn clear_notes(&mut self, cx: &mut Context<Self>) {
        if !self.notes.is_empty() || self.draft.is_some() {
            self.notes.clear();
            self.draft = None;
            cx.notify();
        }
    }

    fn open_draft(&mut self, range: DiffLineRange, window: &mut Window, cx: &mut Context<Self>) {
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Leave a review comment for the agent… (Enter to add)")
        });
        let sub = cx.subscribe_in(&input, window, |this, _, event, _window, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                this.submit_draft(cx);
            }
        });
        let focus = input.read(cx).focus_handle(cx);
        window.focus(&focus, cx);
        self.draft = Some(DraftComment {
            range,
            input,
            _sub: sub,
        });
        cx.notify();
    }

    fn submit_draft(&mut self, cx: &mut Context<Self>) {
        let Some(draft) = self.draft.take() else {
            return;
        };
        let text = draft.input.read(cx).value().trim().to_owned();
        if text.is_empty() {
            cx.notify();
            return;
        }
        let id = self.next_note_id;
        self.next_note_id += 1;
        let note = DiffNote {
            id,
            path: draft.range.path().to_string(),
            side: draft.range.side(),
            start_line: draft.range.start(),
            end_line: draft.range.end(),
            end_side: draft.range.end_side(),
            note: text,
        };
        self.notes.push(note.clone());
        cx.emit(ChangesEvent::AddNote(note));
        cx.notify();
    }

    fn cancel_draft(&mut self, cx: &mut Context<Self>) {
        self.draft = None;
        cx.notify();
    }

    fn delete_note(&mut self, id: u64, cx: &mut Context<Self>) {
        self.notes.retain(|n| n.id != id);
        cx.emit(ChangesEvent::RemoveNote(id));
        cx.notify();
    }

    fn toggle_viewed(&mut self, path: String, cx: &mut Context<Self>) {
        let now_viewed = if self.viewed.remove(&path).is_some() {
            false
        } else {
            let hash = self.file_hashes.get(&path).copied().unwrap_or(0);
            self.viewed.insert(path.clone(), hash);
            true
        };
        if let Some(diff) = &self.diff {
            diff.update(cx, |d, cx| d.set_file_collapsed(&path, now_viewed, cx));
        }
        cx.notify();
    }

    fn run_file_action(&mut self, path: String, action: GitFileActionKind, cx: &mut Context<Self>) {
        self.confirm_discard = None;
        self.confirm_discard_hunk = None;
        self.action_error = None;
        let body = Request::GitFileAction {
            thread_id: self.thread_id.clone(),
            path,
            action,
        };
        request_in(&self.store, body, cx, |this, result, cx| match result {
            Ok(Response::Ok) => this.refresh(cx),
            Ok(other) => {
                this.action_error = Some(format!("unexpected response: {other:?}"));
                cx.notify();
            }
            Err(err) => {
                this.action_error = Some(err.message);
                cx.notify();
            }
        });
    }

    fn apply_hunk(&mut self, patch: String, cached: bool, reverse: bool, cx: &mut Context<Self>) {
        self.confirm_discard_hunk = None;
        self.action_error = None;
        let body = Request::GitApplyPatch {
            thread_id: self.thread_id.clone(),
            patch,
            cached,
            reverse,
        };
        request_in(&self.store, body, cx, |this, result, cx| match result {
            Ok(Response::Ok) => this.refresh(cx),
            Ok(other) => {
                this.action_error = Some(format!("unexpected response: {other:?}"));
                cx.notify();
            }
            Err(err) => {
                this.action_error = Some(err.message);
                cx.notify();
            }
        });
    }

    /// Open the Verification Gates strip and run all configured `[[verify]]` checks.
    pub fn trigger_verify(&mut self, cx: &mut Context<Self>) {
        self.verify.open = true;
        self.run_verify(None, cx);
    }

    fn run_verify(&mut self, check: Option<String>, cx: &mut Context<Self>) {
        self.verify.open = true;
        self.verify.running = true;
        self.verify.error = None;
        self.verify.no_checks_configured = false;
        cx.notify();
        let single = check.is_some();
        let body = Request::RunVerify {
            thread_id: self.thread_id.clone(),
            check,
        };
        request_in(&self.store, body, cx, move |this, result, cx| {
            this.verify.running = false;
            match result {
                Ok(Response::VerifyResults { results }) => {
                    if single {
                        for updated in results {
                            if let Some(existing) = this
                                .verify
                                .results
                                .iter_mut()
                                .find(|r| r.name == updated.name)
                            {
                                *existing = updated;
                            } else {
                                this.verify.results.push(updated);
                            }
                        }
                    } else {
                        this.verify.no_checks_configured = results.is_empty();
                        for r in &results {
                            if !r.passed {
                                this.verify.expanded.insert(r.name.clone());
                            }
                        }
                        this.verify.results = results;
                    }
                }
                Ok(other) => {
                    this.verify.error = Some(format!("unexpected response: {other:?}"));
                }
                Err(err) => {
                    this.verify.error = Some(err.message);
                }
            }
            cx.notify();
        });
    }

    fn open_or_init_verify_config(&mut self, cx: &mut Context<Self>) {
        let rel = ".agentloft/config.toml".to_owned();
        let read_req = Request::ReadFile {
            root: FsRoot::Thread(self.thread_id.clone()),
            rel_path: rel.clone(),
            offset: 0,
        };
        request_in(&self.store, read_req, cx, move |this, result, cx| {
            if result.is_ok() {
                cx.emit(ChangesEvent::OpenFile(rel));
                return;
            }
            let template = "# Project verification gates run from the Changes panel (Verify).\n\
[[verify]]\n\
name = \"Tests\"\n\
command = \"cargo test\"\n";
            let write_req = Request::WriteFile {
                root: FsRoot::Thread(this.thread_id.clone()),
                rel_path: rel.clone(),
                content: template.to_owned(),
            };
            request_in(&this.store, write_req, cx, move |_, write_res, cx| {
                if write_res.is_ok() {
                    cx.emit(ChangesEvent::OpenFile(rel));
                }
            });
        });
    }

    fn fix_verify_failures(&self, cx: &mut Context<Self>) {
        let failed: Vec<&VerifyCheckResult> =
            self.verify.results.iter().filter(|r| !r.passed).collect();
        if failed.is_empty() {
            return;
        }
        let mut prompt = String::from(
            "The following project verification check(s) failed. Please diagnose and fix them, then re-run the checks:\n",
        );
        for f in failed {
            prompt.push_str(&format!("\n### {} (`{}`)", f.name, f.command));
            if let Some(code) = f.exit_code {
                prompt.push_str(&format!(" — exit code {code}"));
            }
            if !f.output.trim().is_empty() {
                prompt.push_str(&format!("\n```\n{}\n```\n", f.output.trim()));
            }
        }
        cx.emit(ChangesEvent::SendPrompt(prompt));
    }

    /// "Turn 3" for the turn the view is scoped to.
    fn turn_label(&self, cx: &Context<Self>) -> Option<String> {
        let DiffScope::Turn(id) = &self.scope else {
            return None;
        };
        let store = self.store.read(cx);
        let ix = store
            .threads
            .get(&self.thread_id)
            .and_then(|t| t.read(cx).model.as_ref())
            .and_then(|m| m.turns.iter().position(|t| &t.id == id));
        Some(match ix {
            Some(ix) => format!("Turn {}", ix + 1),
            None => "Turn".to_owned(),
        })
    }

    fn current_scope_label(&self, cx: &Context<Self>) -> String {
        match &self.scope {
            DiffScope::Origin => self
                .result
                .as_ref()
                .and_then(|r| r.base.as_ref())
                .map_or_else(|| "vs origin".to_owned(), |b| format!("vs {b}")),
            DiffScope::Thread => "this thread's changes".to_owned(),
            DiffScope::LastTurn => "the last turn's changes".to_owned(),
            DiffScope::WorkingTree => "uncommitted changes".to_owned(),
            DiffScope::Turn(_) => self.turn_label(cx).unwrap_or_else(|| "turn changes".into()),
        }
    }

    fn set_scope(&mut self, scope: DiffScope, cx: &mut Context<Self>) {
        if self.scope != scope {
            self.scope = scope;
            self.confirm_discard = None;
            self.refresh(cx);
        }
    }

    fn toggle_split(&mut self, cx: &mut Context<Self>) {
        self.split = !self.split;
        let mode = if self.split {
            DiffMode::Split
        } else {
            DiffMode::Unified
        };
        if let Some(diff) = &self.diff {
            diff.update(cx, |d, cx| d.set_mode(mode, cx));
        }
        cx.notify();
    }
}

impl Render for ChangesView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::of(cx);
        // Name the branch once the daemon has said which one it is.
        let origin = self
            .result
            .as_ref()
            .filter(|r| r.scope == DiffScope::Origin)
            .and_then(|r| r.base.as_ref())
            .map_or_else(|| "vs origin".to_owned(), |b| format!("vs {b}"));
        let mut scopes = vec![
            (DiffScope::Origin, origin),
            (DiffScope::Thread, "This thread".to_owned()),
            (DiffScope::LastTurn, "Last turn".to_owned()),
            (DiffScope::WorkingTree, "Uncommitted".to_owned()),
        ];
        // Opened from a turn's "changed files" card.
        if let Some(label) = self.turn_label(cx) {
            scopes.push((self.scope.clone(), label));
        }
        let mut segmented = h_flex().p(px(2.)).gap(px(2.)).rounded(px(8.)).bg(p.muted);
        for (scope, label) in scopes {
            let active = self.scope == scope;
            segmented = segmented.child(
                div()
                    .id(SharedString::from(format!("scope-{label}")))
                    .px_2()
                    .py(px(3.))
                    .rounded(px(6.))
                    .text_xs()
                    .cursor_pointer()
                    .when(active, |d| {
                        d.bg(p.background)
                            .text_color(p.foreground)
                            .font_weight(FontWeight::MEDIUM)
                    })
                    .when(!active, |d| d.text_color(p.muted_foreground))
                    .child(label)
                    .on_click(cx.listener(move |this, _, _, cx| this.set_scope(scope.clone(), cx))),
            );
        }
        let stats = self.result.as_ref().map(|r| {
            let added: u32 = r.files.iter().map(|f| f.added).sum();
            let removed: u32 = r.files.iter().map(|f| f.removed).sum();
            (r.files.len(), added, removed)
        });
        let viewed_count = self.viewed.len();
        let total_files = stats.map(|(n, _, _)| n).unwrap_or(0);
        let note_count = self.notes.len();
        let has_files = total_files > 0;
        let scope_label = self.current_scope_label(cx);
        let changed_files: Vec<String> = self
            .result
            .as_ref()
            .map(|r| r.files.iter().map(|f| f.path.clone()).collect())
            .unwrap_or_default();

        let header = h_flex()
            .h(px(40.))
            .flex_shrink_0()
            .px_3()
            .gap_2()
            .items_center()
            .border_b_1()
            .border_color(p.border)
            .child(segmented)
            .child(div().flex_1())
            .when_some(
                stats.filter(|(f, _, _)| *f > 0),
                |d, (files, added, removed)| {
                    d.child(
                        h_flex()
                            .gap_1p5()
                            .text_xs()
                            .child(div().text_color(p.muted_foreground).child(
                                if viewed_count > 0 {
                                    format!("{viewed_count}/{files} viewed")
                                } else {
                                    format!("{files} file{}", if files == 1 { "" } else { "s" })
                                },
                            ))
                            .child(div().text_color(p.success).child(format!("+{added}")))
                            .child(div().text_color(p.danger).child(format!("−{removed}"))),
                    )
                },
            )
            .when(note_count > 0, |d| {
                d.child(
                    h_flex()
                        .id("send-diff-notes")
                        .gap_1()
                        .items_center()
                        .px_2()
                        .py(px(3.))
                        .rounded(px(6.))
                        .bg(p.accent)
                        .text_color(p.accent_foreground)
                        .text_xs()
                        .font_weight(FontWeight::MEDIUM)
                        .cursor_pointer()
                        .hover(|d| d.opacity(0.9))
                        .child(Icon::new(IconName::Send).xsmall())
                        .child(format!(
                            "Send {note_count} comment{}",
                            if note_count == 1 { "" } else { "s" }
                        ))
                        .claims_press()
                        .on_click(cx.listener(|_, _, _, cx| cx.emit(ChangesEvent::SendNotes))),
                )
            })
            .child({
                let running = self.verify.running;
                let failed_n = self.verify.results.iter().filter(|r| !r.passed).count();
                let all_passed = !self.verify.results.is_empty() && failed_n == 0 && !running;
                h_flex()
                    .id("verify-checks")
                    .gap_1()
                    .items_center()
                    .px_2()
                    .py(px(3.))
                    .rounded(px(6.))
                    .border_1()
                    .border_color(if failed_n > 0 {
                        p.danger.opacity(0.45)
                    } else if all_passed {
                        p.success.opacity(0.45)
                    } else {
                        p.border
                    })
                    .when(failed_n > 0, |d| {
                        d.bg(p.danger.opacity(0.1)).text_color(p.danger)
                    })
                    .when(all_passed, |d| {
                        d.bg(p.success.opacity(0.1)).text_color(p.success)
                    })
                    .when(failed_n == 0 && !all_passed, |d| d.text_color(p.foreground))
                    .text_xs()
                    .cursor_pointer()
                    .hover(|d| d.bg(p.hover))
                    .child(if running {
                        Spinner::new().xsmall().color(p.accent).into_any_element()
                    } else if failed_n > 0 {
                        Icon::new(IconName::CircleAlert).xsmall().into_any_element()
                    } else if all_passed {
                        Icon::new(IconName::Check).xsmall().into_any_element()
                    } else {
                        Icon::new(IconName::Play).xsmall().into_any_element()
                    })
                    .child(if running {
                        "Verifying…".to_owned()
                    } else if failed_n > 0 {
                        format!("{failed_n} failed")
                    } else if all_passed {
                        "Verified".to_owned()
                    } else {
                        "Verify".to_owned()
                    })
                    .tooltip(|window, cx| {
                        gpui_kit::component::tooltip::Tooltip::new(
                            "Run [[verify]] checks from .agentloft/config.toml",
                        )
                        .build(window, cx)
                    })
                    .claims_press()
                    .on_click(cx.listener(|this, _, _, cx| {
                        if this.verify.running {
                            this.verify.open = !this.verify.open;
                            cx.notify();
                        } else if this.verify.open && !this.verify.results.is_empty() {
                            this.verify.open = false;
                            cx.notify();
                        } else {
                            this.run_verify(None, cx);
                        }
                    }))
            })
            .when(has_files, |d| {
                let files = changed_files.clone();
                let label = scope_label.clone();
                d.child(
                    h_flex()
                        .id("review-changes")
                        .gap_1()
                        .items_center()
                        .px_2()
                        .py(px(3.))
                        .rounded(px(6.))
                        .border_1()
                        .border_color(p.border)
                        .text_xs()
                        .text_color(p.foreground)
                        .cursor_pointer()
                        .hover(|d| d.bg(p.hover))
                        .child(Icon::new(IconName::Sparkles).xsmall())
                        .child("Review")
                        .tooltip(|window, cx| {
                            gpui_kit::component::tooltip::Tooltip::new(
                                "Ask the agent to review these changes for bugs and regressions",
                            )
                            .build(window, cx)
                        })
                        .claims_press()
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.emit(ChangesEvent::ReviewChanges {
                                scope_label: label.clone(),
                                files: files.clone(),
                            });
                        })),
                )
            })
            .when(self.diff.is_some(), |d| {
                d.child(
                    div()
                        .id("prev-change")
                        .p_1()
                        .rounded(px(6.))
                        .cursor_pointer()
                        .text_color(p.muted_foreground)
                        .hover(|d| d.bg(p.hover).text_color(p.foreground))
                        .child(Icon::new(IconName::ChevronUp).small())
                        .tooltip(|window, cx| {
                            gpui_kit::component::tooltip::Tooltip::new("Previous change")
                                .build(window, cx)
                        })
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(diff) = &this.diff {
                                diff.update(cx, |d, cx| d.previous_change(cx));
                            }
                        })),
                )
                .child(
                    div()
                        .id("next-change")
                        .p_1()
                        .rounded(px(6.))
                        .cursor_pointer()
                        .text_color(p.muted_foreground)
                        .hover(|d| d.bg(p.hover).text_color(p.foreground))
                        .child(Icon::new(IconName::ChevronDown).small())
                        .tooltip(|window, cx| {
                            gpui_kit::component::tooltip::Tooltip::new("Next change")
                                .build(window, cx)
                        })
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(diff) = &this.diff {
                                diff.update(cx, |d, cx| d.next_change(cx));
                            }
                        })),
                )
            })
            .child(
                div()
                    .id("split-toggle")
                    .p_1()
                    .rounded(px(6.))
                    .cursor_pointer()
                    .text_color(p.muted_foreground)
                    .hover(|d| d.bg(p.hover).text_color(p.foreground))
                    .child(
                        Icon::new(if self.split {
                            IconName::Rows2
                        } else {
                            IconName::Columns2
                        })
                        .small(),
                    )
                    .tooltip({
                        let split = self.split;
                        move |window, cx| {
                            gpui_kit::component::tooltip::Tooltip::new(if split {
                                "Unified diff"
                            } else {
                                "Side-by-side diff"
                            })
                            .build(window, cx)
                        }
                    })
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_split(cx))),
            )
            .child(
                div()
                    .id("refresh-diff")
                    .p_1()
                    .rounded(px(6.))
                    .cursor_pointer()
                    .text_color(p.muted_foreground)
                    .hover(|d| d.bg(p.hover).text_color(p.foreground))
                    .child(Icon::new(IconName::RefreshCw).small())
                    .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
            );

        let note = self.result.as_ref().and_then(|r| r.note.clone());
        let body = if let Some(err) = &self.error {
            centered(&p, IconName::CircleAlert, err.clone(), true)
        } else if self.loading && self.diff.is_none() {
            v_flex()
                .flex_1()
                .items_center()
                .justify_center()
                .child(Spinner::new().color(p.muted_foreground))
                .into_any_element()
        } else if let Some(note) = note {
            centered(&p, IconName::GitCompare, note, false)
        } else if let Some(diff) = &self.diff {
            let omitted = self
                .result
                .as_ref()
                .map(|r| r.omitted.as_slice())
                .unwrap_or_default();

            // Build DiffAnnotations & DiffDecorations for queued notes and any open draft.
            let mut annotations: Vec<DiffAnnotation> = self
                .notes
                .iter()
                .map(|n| {
                    DiffAnnotation::line(
                        SharedString::from(format!("diff-note-{}", n.id)),
                        n.end_position(),
                    )
                })
                .collect();
            let mut decorations: Vec<DiffDecoration> = self
                .notes
                .iter()
                .map(|n| DiffDecoration::new(n.range()).with_background(p.accent.opacity(0.14)))
                .collect();
            if let Some(draft) = &self.draft {
                let end_pos = DiffLinePosition::new(
                    draft.range.path().clone(),
                    draft.range.end_side(),
                    draft.range.end(),
                );
                annotations.push(DiffAnnotation::line("diff-draft-comment", end_pos));
                decorations.push(
                    DiffDecoration::new(draft.range.clone())
                        .with_background(p.accent.opacity(0.22)),
                );
            }

            let is_working_tree = self.scope == DiffScope::WorkingTree;
            if is_working_tree {
                for hunk in &self.hunks {
                    annotations.push(DiffAnnotation::line(
                        SharedString::from(format!("diff-hunk-{}", hunk.id)),
                        DiffLinePosition::new(
                            hunk.path.clone(),
                            hunk.anchor_side,
                            hunk.anchor_line,
                        ),
                    ));
                }
            }

            let view = cx.entity().downgrade();
            let view_add = view.clone();
            let view_ann = view.clone();
            let view_hdr = view.clone();
            let notes_snapshot = self.notes.clone();
            let hunks_snapshot = self.hunks.clone();
            let confirm_discard_hunk = self.confirm_discard_hunk;
            let draft_info = self
                .draft
                .as_ref()
                .map(|d| (d.range.clone(), d.input.clone()));
            let viewed_snapshot = self.viewed.clone();
            let confirm_discard = self.confirm_discard.clone();

            let diff_el = Diff::new(diff)
                .size_full()
                .hover_highlight(DiffHoverHighlight::Both)
                .annotations(annotations)
                .decorations(decorations)
                .on_add_annotation(move |range, window, cx| {
                    let range = range.clone();
                    let _ = view_add.update(cx, |this, cx| this.open_draft(range, window, cx));
                })
                .render_annotation(move |ann, _window, cx| {
                    let p = Palette::of(cx);
                    let id_str = ann.id().to_string();
                    if id_str == "diff-draft-comment"
                        && let Some((range, input)) = &draft_info
                    {
                        let loc = if range.start() == range.end() {
                            format!("{}:{}", range.path(), range.start())
                        } else {
                            let lo = range.start().min(range.end());
                            let hi = range.start().max(range.end());
                            format!("{}:{lo}–{hi}", range.path())
                        };
                        let view_submit = view_ann.clone();
                        let view_cancel = view_ann.clone();
                        return div()
                            .px_3()
                            .py_2()
                            .bg(p.elevated)
                            .border_y_1()
                            .border_color(p.accent.opacity(0.45))
                            .child(
                                v_flex()
                                    .gap_2()
                                    .child(
                                        h_flex()
                                            .items_center()
                                            .gap_2()
                                            .text_xs()
                                            .text_color(p.muted_foreground)
                                            .child(Icon::new(IconName::MessageSquarePlus).xsmall())
                                            .child(format!("Comment on {loc}")),
                                    )
                                    .child(Input::new(input))
                                    .child(
                                        h_flex()
                                            .justify_end()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .id("diff-draft-cancel")
                                                    .px_2p5()
                                                    .py_1()
                                                    .rounded(px(6.))
                                                    .text_xs()
                                                    .text_color(p.muted_foreground)
                                                    .cursor_pointer()
                                                    .hover(|d| {
                                                        d.bg(p.hover).text_color(p.foreground)
                                                    })
                                                    .child("Cancel")
                                                    .claims_press()
                                                    .on_click(move |_, _, cx| {
                                                        let _ = view_cancel
                                                            .update(cx, |this, cx| {
                                                                this.cancel_draft(cx)
                                                            });
                                                    }),
                                            )
                                            .child(
                                                div()
                                                    .id("diff-draft-add")
                                                    .px_2p5()
                                                    .py_1()
                                                    .rounded(px(6.))
                                                    .bg(p.accent)
                                                    .text_color(p.accent_foreground)
                                                    .text_xs()
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .cursor_pointer()
                                                    .hover(|d| d.opacity(0.9))
                                                    .child("Add comment")
                                                    .claims_press()
                                                    .on_click(move |_, _, cx| {
                                                        let _ = view_submit
                                                            .update(cx, |this, cx| {
                                                                this.submit_draft(cx)
                                                            });
                                                    }),
                                            ),
                                    ),
                            )
                            .into_any_element();
                    }
                    if let Some(num) = id_str
                        .strip_prefix("diff-note-")
                        .and_then(|s| s.parse::<u64>().ok())
                        && let Some(note) = notes_snapshot.iter().find(|n| n.id == num)
                    {
                        let view_del = view_ann.clone();
                        return div()
                            .px_3()
                            .py_1p5()
                            .bg(p.accent.opacity(0.08))
                            .border_y_1()
                            .border_color(p.accent.opacity(0.3))
                            .child(
                                h_flex()
                                    .items_start()
                                    .gap_2()
                                    .child(
                                        div()
                                            .flex_none()
                                            .mt(px(2.))
                                            .text_color(p.accent)
                                            .child(Icon::new(IconName::MessageSquare).xsmall()),
                                    )
                                    .child(
                                        v_flex()
                                            .flex_1()
                                            .min_w_0()
                                            .gap(px(2.))
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(p.muted_foreground)
                                                    .child(note.location()),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(p.foreground)
                                                    .child(note.note.clone()),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .id(SharedString::from(format!("diff-note-del-{num}")))
                                            .p_1()
                                            .rounded(px(5.))
                                            .text_color(p.muted_foreground)
                                            .cursor_pointer()
                                            .hover(|d| d.bg(p.hover).text_color(p.danger))
                                            .child(Icon::new(IconName::Trash).xsmall())
                                            .claims_press()
                                            .on_click(move |_, _, cx| {
                                                let _ = view_del.update(cx, |this, cx| {
                                                    this.delete_note(num, cx)
                                                });
                                            }),
                                    ),
                            )
                            .into_any_element();
                    }
                    if let Some(hunk_id) = id_str
                        .strip_prefix("diff-hunk-")
                        .and_then(|s| s.parse::<usize>().ok())
                        && let Some(hunk) = hunks_snapshot.iter().find(|h| h.id == hunk_id)
                    {
                        let view_stage = view_ann.clone();
                        let view_discard = view_ann.clone();
                        let patch_stage = hunk.patch.clone();
                        let patch_discard = hunk.patch.clone();
                        let confirming = confirm_discard_hunk == Some(hunk_id);
                        return h_flex()
                            .px_3()
                            .py(px(3.))
                            .gap_2()
                            .items_center()
                            .bg(p.muted.opacity(0.45))
                            .border_y_1()
                            .border_color(p.border.opacity(0.7))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_xs()
                                    .font_family(p.mono.clone())
                                    .text_color(p.faint_foreground)
                                    .child(hunk.header.clone()),
                            )
                            .child(
                                div()
                                    .id(SharedString::from(format!("stage-hunk-{hunk_id}")))
                                    .px_1p5()
                                    .py(px(1.))
                                    .rounded(px(4.))
                                    .text_xs()
                                    .text_color(p.muted_foreground)
                                    .cursor_pointer()
                                    .hover(|d| d.bg(p.hover).text_color(p.foreground))
                                    .child("Stage hunk")
                                    .claims_press()
                                    .on_click(move |_, _, cx| {
                                        let _ = view_stage.update(cx, |this, cx| {
                                            this.apply_hunk(patch_stage.clone(), true, false, cx)
                                        });
                                    }),
                            )
                            .child(
                                div()
                                    .id(SharedString::from(format!("discard-hunk-{hunk_id}")))
                                    .px_1p5()
                                    .py(px(1.))
                                    .rounded(px(4.))
                                    .text_xs()
                                    .cursor_pointer()
                                    .when(confirming, |d| {
                                        d.bg(p.danger.opacity(0.15))
                                            .text_color(p.danger)
                                            .font_weight(FontWeight::MEDIUM)
                                    })
                                    .when(!confirming, |d| {
                                        d.text_color(p.muted_foreground)
                                            .hover(|d| d.bg(p.hover).text_color(p.danger))
                                    })
                                    .child(if confirming {
                                        "Discard hunk?"
                                    } else {
                                        "Discard hunk"
                                    })
                                    .claims_press()
                                    .on_click(move |_, _, cx| {
                                        let _ = view_discard.update(cx, |this, cx| {
                                            if this.confirm_discard_hunk == Some(hunk_id) {
                                                this.apply_hunk(
                                                    patch_discard.clone(),
                                                    false,
                                                    true,
                                                    cx,
                                                );
                                            } else {
                                                this.confirm_discard_hunk = Some(hunk_id);
                                                cx.notify();
                                            }
                                        });
                                    }),
                            )
                            .into_any_element();
                    }
                    div().into_any_element()
                })
                .render_header_suffix(move |file, _window, cx| {
                    let p = Palette::of(cx);
                    let path = file.path().to_string();
                    let is_viewed = viewed_snapshot.contains_key(&path);
                    let confirming = confirm_discard.as_deref() == Some(path.as_str());
                    let view_open = view_hdr.clone();
                    let view_viewed = view_hdr.clone();
                    let view_stage = view_hdr.clone();
                    let view_unstage = view_hdr.clone();
                    let view_discard = view_hdr.clone();
                    let path_open = path.clone();
                    let path_viewed = path.clone();
                    let path_stage = path.clone();
                    let path_unstage = path.clone();
                    let path_discard = path.clone();
                    h_flex()
                        .gap_1()
                        .items_center()
                        .when(is_working_tree, |d| {
                            d.child(
                                div()
                                    .id(SharedString::from(format!("stage-{path}")))
                                    .px_1p5()
                                    .py(px(2.))
                                    .rounded(px(5.))
                                    .text_xs()
                                    .text_color(p.muted_foreground)
                                    .cursor_pointer()
                                    .hover(|d| d.bg(p.hover).text_color(p.foreground))
                                    .child("Stage")
                                    .claims_press()
                                    .on_click(move |_, _, cx| {
                                        cx.stop_propagation();
                                        let _ = view_stage.update(cx, |this, cx| {
                                            this.run_file_action(
                                                path_stage.clone(),
                                                GitFileActionKind::Stage,
                                                cx,
                                            )
                                        });
                                    }),
                            )
                            .child(
                                div()
                                    .id(SharedString::from(format!("unstage-{path}")))
                                    .px_1p5()
                                    .py(px(2.))
                                    .rounded(px(5.))
                                    .text_xs()
                                    .text_color(p.muted_foreground)
                                    .cursor_pointer()
                                    .hover(|d| d.bg(p.hover).text_color(p.foreground))
                                    .child("Unstage")
                                    .claims_press()
                                    .on_click(move |_, _, cx| {
                                        cx.stop_propagation();
                                        let _ = view_unstage.update(cx, |this, cx| {
                                            this.run_file_action(
                                                path_unstage.clone(),
                                                GitFileActionKind::Unstage,
                                                cx,
                                            )
                                        });
                                    }),
                            )
                            .child(
                                div()
                                    .id(SharedString::from(format!("discard-{path}")))
                                    .px_1p5()
                                    .py(px(2.))
                                    .rounded(px(5.))
                                    .text_xs()
                                    .cursor_pointer()
                                    .when(confirming, |d| {
                                        d.bg(p.danger.opacity(0.15))
                                            .text_color(p.danger)
                                            .font_weight(FontWeight::MEDIUM)
                                    })
                                    .when(!confirming, |d| {
                                        d.text_color(p.muted_foreground)
                                            .hover(|d| d.bg(p.hover).text_color(p.danger))
                                    })
                                    .child(if confirming { "Discard?" } else { "Discard" })
                                    .claims_press()
                                    .on_click(move |_, _, cx| {
                                        cx.stop_propagation();
                                        let _ = view_discard.update(cx, |this, cx| {
                                            if this.confirm_discard.as_deref()
                                                == Some(path_discard.as_str())
                                            {
                                                this.run_file_action(
                                                    path_discard.clone(),
                                                    GitFileActionKind::Discard,
                                                    cx,
                                                );
                                            } else {
                                                this.confirm_discard = Some(path_discard.clone());
                                                cx.notify();
                                            }
                                        });
                                    }),
                            )
                        })
                        .child(
                            div()
                                .id(SharedString::from(format!("open-file-{path}")))
                                .p(px(3.))
                                .rounded(px(5.))
                                .text_color(p.muted_foreground)
                                .cursor_pointer()
                                .hover(|d| d.bg(p.hover).text_color(p.foreground))
                                .child(Icon::new(IconName::FileCode).xsmall())
                                .tooltip(|window, cx| {
                                    gpui_kit::component::tooltip::Tooltip::new("Open file")
                                        .build(window, cx)
                                })
                                .claims_press()
                                .on_click(move |_, _, cx| {
                                    cx.stop_propagation();
                                    let _ = view_open.update(cx, |_, cx| {
                                        cx.emit(ChangesEvent::OpenFile(path_open.clone()))
                                    });
                                }),
                        )
                        .child(
                            h_flex()
                                .id(SharedString::from(format!("viewed-{path}")))
                                .gap_1()
                                .items_center()
                                .px_1p5()
                                .py(px(2.))
                                .rounded(px(5.))
                                .text_xs()
                                .cursor_pointer()
                                .when(is_viewed, |d| {
                                    d.bg(p.success.opacity(0.15))
                                        .text_color(p.success)
                                        .font_weight(FontWeight::MEDIUM)
                                })
                                .when(!is_viewed, |d| {
                                    d.text_color(p.muted_foreground)
                                        .hover(|d| d.bg(p.hover).text_color(p.foreground))
                                })
                                .child(
                                    Icon::new(if is_viewed {
                                        IconName::Check
                                    } else {
                                        IconName::Eye
                                    })
                                    .xsmall(),
                                )
                                .child("Viewed")
                                .claims_press()
                                .on_click(move |_, _, cx| {
                                    cx.stop_propagation();
                                    let _ = view_viewed.update(cx, |this, cx| {
                                        this.toggle_viewed(path_viewed.clone(), cx)
                                    });
                                }),
                        )
                });

            v_flex()
                .flex_1()
                .min_h_0()
                .when_some(self.action_error.clone(), |d, err| {
                    d.child(
                        div()
                            .px_3()
                            .py_1p5()
                            .text_xs()
                            .text_color(p.danger)
                            .bg(p.danger.opacity(0.08))
                            .border_b_1()
                            .border_color(p.border)
                            .child(err),
                    )
                })
                .when(!omitted.is_empty(), |d| {
                    d.child(
                        div()
                            .px_3()
                            .py_1p5()
                            .text_xs()
                            .text_color(p.muted_foreground)
                            .border_b_1()
                            .border_color(p.border)
                            .child(too_large_note(omitted)),
                    )
                })
                .child(div().flex_1().min_h_0().child(diff_el))
                .into_any_element()
        } else {
            div().flex_1().into_any_element()
        };
        let verify_drawer = self.verify.open.then(|| self.render_verify_drawer(&p, cx));
        v_flex()
            .size_full()
            .child(header)
            .children(verify_drawer)
            .child(body)
    }
}

impl ChangesView {
    fn render_verify_drawer(&self, p: &Palette, cx: &Context<Self>) -> gpui_kit::AnyElement {
        let failed_count = self.verify.results.iter().filter(|r| !r.passed).count();
        let mut box_el = v_flex()
            .flex_shrink_0()
            .max_h(px(260.))
            .bg(p.elevated)
            .border_b_1()
            .border_color(p.border);

        // Top bar of verify drawer
        box_el = box_el.child(
            h_flex()
                .px_3()
                .py_1p5()
                .gap_2()
                .items_center()
                .border_b_1()
                .border_color(p.border.opacity(0.6))
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.foreground)
                        .child("Verification gates"),
                )
                .child(div().flex_1())
                .when(failed_count > 0 && !self.verify.running, |d| {
                    d.child(
                        h_flex()
                            .id("verify-fix-failures")
                            .gap_1()
                            .items_center()
                            .px_2()
                            .py(px(2.))
                            .rounded(px(5.))
                            .bg(p.accent)
                            .text_color(p.accent_foreground)
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .cursor_pointer()
                            .hover(|d| d.opacity(0.9))
                            .child(Icon::new(IconName::Sparkles).xsmall())
                            .child(format!(
                                "Fix {failed_count} failure{}",
                                if failed_count == 1 { "" } else { "s" }
                            ))
                            .claims_press()
                            .on_click(cx.listener(|this, _, _, cx| this.fix_verify_failures(cx))),
                    )
                })
                .when(!self.verify.running, |d| {
                    d.child(
                        div()
                            .id("verify-rerun-all")
                            .px_1p5()
                            .py(px(2.))
                            .rounded(px(5.))
                            .text_xs()
                            .text_color(p.muted_foreground)
                            .cursor_pointer()
                            .hover(|d| d.bg(p.hover).text_color(p.foreground))
                            .child("Re-run")
                            .claims_press()
                            .on_click(cx.listener(|this, _, _, cx| this.run_verify(None, cx))),
                    )
                })
                .child(
                    div()
                        .id("verify-open-config")
                        .px_1p5()
                        .py(px(2.))
                        .rounded(px(5.))
                        .text_xs()
                        .text_color(p.muted_foreground)
                        .cursor_pointer()
                        .hover(|d| d.bg(p.hover).text_color(p.foreground))
                        .child("Config")
                        .claims_press()
                        .on_click(
                            cx.listener(|this, _, _, cx| this.open_or_init_verify_config(cx)),
                        ),
                )
                .child(
                    div()
                        .id("verify-close")
                        .p(px(2.))
                        .rounded(px(5.))
                        .text_color(p.muted_foreground)
                        .cursor_pointer()
                        .hover(|d| d.bg(p.hover).text_color(p.foreground))
                        .child(Icon::new(IconName::X).xsmall())
                        .claims_press()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.verify.open = false;
                            cx.notify();
                        })),
                ),
        );

        let mut content = v_flex()
            .id("verify-results-scroll")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .px_3()
            .py_2()
            .gap_1p5();

        if self.verify.running && self.verify.results.is_empty() {
            content = content.child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .py_1()
                    .text_xs()
                    .text_color(p.muted_foreground)
                    .child(Spinner::new().xsmall().color(p.accent))
                    .child("Running verification checks…"),
            );
        } else if let Some(err) = &self.verify.error {
            content = content.child(div().text_xs().text_color(p.danger).child(err.clone()));
        } else if self.verify.no_checks_configured {
            content = content.child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .text_xs()
                    .text_color(p.muted_foreground)
                    .child("No [[verify]] checks configured in .agentloft/config.toml.")
                    .child(
                        div()
                            .id("verify-create-config")
                            .px_2()
                            .py(px(2.))
                            .rounded(px(5.))
                            .border_1()
                            .border_color(p.border)
                            .text_color(p.foreground)
                            .cursor_pointer()
                            .hover(|d| d.bg(p.hover))
                            .child("Create config")
                            .claims_press()
                            .on_click(
                                cx.listener(|this, _, _, cx| this.open_or_init_verify_config(cx)),
                            ),
                    ),
            );
        } else {
            for (ix, res) in self.verify.results.iter().enumerate() {
                let expanded = self.verify.expanded.contains(&res.name);
                let name_toggle = res.name.clone();
                let name_rerun = res.name.clone();
                let has_output = !res.output.trim().is_empty();
                let dur = if res.duration_ms < 1000 {
                    format!("{}ms", res.duration_ms)
                } else {
                    format!("{:.1}s", res.duration_ms as f64 / 1000.0)
                };
                content = content.child(
                    v_flex()
                        .rounded(px(6.))
                        .border_1()
                        .border_color(if res.passed {
                            p.border.opacity(0.6)
                        } else {
                            p.danger.opacity(0.35)
                        })
                        .bg(if res.passed {
                            p.background
                        } else {
                            p.danger.opacity(0.05)
                        })
                        .child(
                            h_flex()
                                .id(("verify-row", ix))
                                .px_2()
                                .py_1()
                                .gap_2()
                                .items_center()
                                .when(has_output, |d| d.cursor_pointer())
                                .child(
                                    div()
                                        .text_color(if res.passed { p.success } else { p.danger })
                                        .child(
                                            Icon::new(if res.passed {
                                                IconName::Check
                                            } else {
                                                IconName::X
                                            })
                                            .xsmall(),
                                        ),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(p.foreground)
                                        .child(res.name.clone()),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text_xs()
                                        .font_family(p.mono.clone())
                                        .text_color(p.faint_foreground)
                                        .child(res.command.clone()),
                                )
                                .child(div().text_xs().text_color(p.faint_foreground).child(dur))
                                .when(!self.verify.running, |d| {
                                    d.child(
                                        div()
                                            .id(("verify-one", ix))
                                            .p(px(2.))
                                            .rounded(px(4.))
                                            .text_color(p.muted_foreground)
                                            .cursor_pointer()
                                            .hover(|d| d.bg(p.hover).text_color(p.foreground))
                                            .child(Icon::new(IconName::RefreshCw).xsmall())
                                            .claims_press()
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.run_verify(Some(name_rerun.clone()), cx);
                                            })),
                                    )
                                })
                                .when(has_output, |d| {
                                    d.child(
                                        Icon::new(if expanded {
                                            IconName::ChevronDown
                                        } else {
                                            IconName::ChevronRight
                                        })
                                        .xsmall(),
                                    )
                                    .on_click(cx.listener(
                                        move |this, _, _, cx| {
                                            if !this.verify.expanded.remove(&name_toggle) {
                                                this.verify.expanded.insert(name_toggle.clone());
                                            }
                                            cx.notify();
                                        },
                                    ))
                                }),
                        )
                        .when(expanded && has_output, |d| {
                            d.child(
                                div()
                                    .px_2p5()
                                    .py_1p5()
                                    .border_t_1()
                                    .border_color(p.border.opacity(0.6))
                                    .text_xs()
                                    .font_family(p.mono.clone())
                                    .text_color(p.muted_foreground)
                                    .child(res.output.clone()),
                            )
                        }),
                );
            }
        }

        box_el.child(content).into_any_element()
    }
}

/// Extract individual unified diff hunks so each hunk can be staged or
/// discarded independently with `git apply`.
fn parse_hunks(patch: &str) -> Vec<DiffHunk> {
    let mut out = Vec::new();
    let mut next_id = 1usize;
    let lines: Vec<&str> = patch.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        if !lines[i].starts_with("diff --git ") {
            i += 1;
            continue;
        }
        let header_start = i;
        let path = lines[i]
            .strip_prefix("diff --git ")
            .and_then(|rest| rest.split_once(" b/"))
            .map(|(_, b)| b.trim().to_owned())
            .unwrap_or_default();
        i += 1;
        while i < lines.len()
            && !lines[i].starts_with("@@ ")
            && !lines[i].starts_with("diff --git ")
        {
            i += 1;
        }
        let file_header = lines[header_start..i].join("\n");
        let has_file_markers = lines[header_start..i].iter().any(|l| l.starts_with("--- "))
            && lines[header_start..i].iter().any(|l| l.starts_with("+++ "));
        while i < lines.len() && !lines[i].starts_with("diff --git ") {
            if !lines[i].starts_with("@@ ") {
                i += 1;
                continue;
            }
            let hunk_start = i;
            let hunk_header = lines[i];
            i += 1;
            while i < lines.len()
                && !lines[i].starts_with("@@ ")
                && !lines[i].starts_with("diff --git ")
            {
                i += 1;
            }
            if !has_file_markers || path.is_empty() {
                continue;
            }
            let Some((old_start, old_count, new_start, new_count)) = parse_hunk_coords(hunk_header)
            else {
                continue;
            };
            let (anchor_side, anchor_line) = if new_count > 0 {
                (DiffSide::Modified, new_start + new_count - 1)
            } else {
                (
                    DiffSide::Original,
                    old_start.max(1) + old_count.saturating_sub(1),
                )
            };
            let mut single = String::with_capacity(file_header.len() + 256);
            single.push_str(&file_header);
            single.push('\n');
            for l in &lines[hunk_start..i] {
                single.push_str(l);
                single.push('\n');
            }
            out.push(DiffHunk {
                id: next_id,
                path: path.clone(),
                header: hunk_header.to_owned(),
                anchor_side,
                anchor_line,
                patch: single,
            });
            next_id += 1;
        }
    }
    out
}

/// Parse `@@ -old_start[,old_count] +new_start[,new_count] @@...`.
fn parse_hunk_coords(header: &str) -> Option<(usize, usize, usize, usize)> {
    let rest = header.strip_prefix("@@ ")?;
    let range_part = rest.split(" @@").next()?;
    let mut parts = range_part.split_whitespace();
    let old = parts.next()?.strip_prefix('-')?;
    let new = parts.next()?.strip_prefix('+')?;
    let parse_pair = |s: &str| -> Option<(usize, usize)> {
        if let Some((a, b)) = s.split_once(',') {
            Some((a.parse().ok()?, b.parse().ok()?))
        } else {
            Some((s.parse().ok()?, 1))
        }
    };
    let (os, oc) = parse_pair(old)?;
    let (ns, nc) = parse_pair(new)?;
    Some((os, oc, ns, nc))
}

/// Split a unified patch by `diff --git` sections and hash each file's section
/// so viewed state resets automatically if that file's diff changes.
fn per_file_hashes(patch: &str) -> HashMap<String, u64> {
    let mut map = HashMap::new();
    for section in patch.split("\ndiff --git ") {
        let header = section.lines().next().unwrap_or("");
        let rest = header.strip_prefix("diff --git ").unwrap_or(header);
        if let Some((_, b_part)) = rest.split_once(" b/") {
            let path = b_part.trim().to_owned();
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            section.hash(&mut hasher);
            map.insert(path, hasher.finish());
        }
    }
    map
}

/// Which files' changes aren't shown, and why.
fn too_large_note(omitted: &[String]) -> String {
    let name = |path: &String| path.rsplit('/').next().unwrap_or(path).to_owned();
    match omitted {
        [one] => format!("{} is too large to show here.", name(one)),
        [first, rest @ ..] => format!(
            "{} and {} more are too large to show here.",
            name(first),
            rest.len()
        ),
        [] => String::new(),
    }
}

fn centered(p: &Palette, icon: IconName, text: String, error: bool) -> gpui_kit::AnyElement {
    v_flex()
        .flex_1()
        .items_center()
        .justify_center()
        .gap_2()
        .px_6()
        .text_sm()
        .text_color(if error { p.danger } else { p.muted_foreground })
        .child(Icon::new(icon).large())
        .child(text)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file whose changes were left out keeps only its header: the diff
    /// still parses, with it listed as an empty file among the others.
    #[test]
    fn a_header_only_file_parses_among_the_others() {
        let patch = concat!(
            "diff --git a/a.txt b/a.txt\n",
            "index 5626abf..f719efd 100644\n",
            "--- a/a.txt\n",
            "+++ b/a.txt\n",
            "@@ -1,2 +1,2 @@\n",
            " one\n",
            "-two\n",
            "+TWO\n",
            "diff --git a/big page.htm b/big page.htm\n",
            "new file mode 100644\n",
            "index 0000000..1b2c3d4\n",
            "diff --git a/z.txt b/z.txt\n",
            "new file mode 100644\n",
            "index 0000000..8e8c1a1\n",
            "--- /dev/null\n",
            "+++ b/z.txt\n",
            "@@ -0,0 +1 @@\n",
            "+last\n",
        );
        let files = DiffFile::parse(patch).expect("parses");
        let paths: Vec<&str> = files.iter().map(|f| f.path().as_ref()).collect();
        assert_eq!(paths, ["a.txt", "big page.htm", "z.txt"]);
        assert_eq!(files[0].additions(), 1);
        assert_eq!(files[1].additions(), 0);
        assert_eq!(files[2].additions(), 1);
    }

    #[test]
    fn the_note_names_what_is_left_out() {
        assert_eq!(
            too_large_note(&["assets/sec/s1.htm".into()]),
            "s1.htm is too large to show here."
        );
        assert_eq!(
            too_large_note(&["a/x.so".into(), "b.rlib".into(), "c".into()]),
            "x.so and 2 more are too large to show here."
        );
    }

    #[test]
    fn diff_notes_format_cleanly() {
        let notes = vec![
            DiffNote {
                id: 1,
                path: "src/main.rs".into(),
                side: DiffSide::Modified,
                start_line: 12,
                end_line: 12,
                end_side: DiffSide::Modified,
                note: "Avoid unwrap here".into(),
            },
            DiffNote {
                id: 2,
                path: "src/lib.rs".into(),
                side: DiffSide::Modified,
                start_line: 20,
                end_line: 25,
                end_side: DiffSide::Modified,
                note: "Extract into helper".into(),
            },
        ];
        let block = diff_notes_block(&notes);
        assert!(block.contains("1. `src/main.rs:12`: Avoid unwrap here"));
        assert!(block.contains("2. `src/lib.rs:20–25`: Extract into helper"));
        assert_eq!(notes[0].chip_label(), "main.rs:12");
        assert_eq!(notes[1].chip_label(), "lib.rs:20–25");
    }

    #[test]
    fn per_file_hashes_detect_changes() {
        let p1 = "diff --git a/a.rs b/a.rs\n+hello\ndiff --git a/b.rs b/b.rs\n+world\n";
        let p2 = "diff --git a/a.rs b/a.rs\n+hello\ndiff --git a/b.rs b/b.rs\n+changed\n";
        let h1 = per_file_hashes(p1);
        let h2 = per_file_hashes(p2);
        assert_eq!(h1.get("a.rs"), h2.get("a.rs"));
        assert_ne!(h1.get("b.rs"), h2.get("b.rs"));
    }

    #[test]
    fn parse_hunks_extracts_independent_single_hunk_patches() {
        let patch = concat!(
            "diff --git a/src/lib.rs b/src/lib.rs\n",
            "index 1111111..2222222 100644\n",
            "--- a/src/lib.rs\n",
            "+++ b/src/lib.rs\n",
            "@@ -1,2 +1,3 @@\n",
            " fn a() {}\n",
            "+fn b() {}\n",
            " fn c() {}\n",
            "@@ -20,2 +21,2 @@\n",
            "-let x = 1;\n",
            "+let x = 2;\n",
            " let y = 3;\n",
        );
        let hunks = parse_hunks(patch);
        assert_eq!(hunks.len(), 2);
        assert_eq!(hunks[0].path, "src/lib.rs");
        assert_eq!(hunks[0].anchor_side, DiffSide::Modified);
        assert_eq!(hunks[0].anchor_line, 3);
        assert!(hunks[0].patch.contains("+++ b/src/lib.rs"));
        assert!(hunks[0].patch.contains("+fn b() {}"));
        assert!(!hunks[0].patch.contains("let x = 2;"));

        assert_eq!(hunks[1].anchor_line, 22);
        assert!(hunks[1].patch.contains("+++ b/src/lib.rs"));
        assert!(hunks[1].patch.contains("+let x = 2;"));
        assert!(!hunks[1].patch.contains("+fn b() {}"));
    }
}

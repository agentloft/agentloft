//! Needs-Attention Inbox (Mission Control): aggregates every thread across all
//! projects that needs a decision or review — pending approvals/questions,
//! failing PR checks or changes requested, usage-limit pauses, failed turns,
//! and unread completed runs — with quick actions and persistent mark-as-read
//! tracking right from the triage list.

use crate::press::ClaimsPress as _;
use crate::store::AppStore;
use crate::theme::Palette;
use gpui_kit::assets::IconName;
use gpui_kit::component::{Icon, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    App, Context, Entity, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    Render, SharedString, StatefulInteractiveElement as _, Styled as _, Window, div,
    prelude::FluentBuilder as _, px,
};
use loft_protocol::{
    DecisionKind, PullRequest, RequestKind, RequestStatus, ReviewDecision, Thread, ThreadId,
    ThreadStatus,
};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    Approval,
    PullRequest,
    Limit,
    Error,
    Completed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Filter {
    All,
    Approvals,
    Issues,
    Completed,
}

impl Filter {
    fn matches(self, kind: Kind) -> bool {
        match self {
            Filter::All => true,
            Filter::Approvals => kind == Kind::Approval,
            Filter::Issues => matches!(kind, Kind::PullRequest | Kind::Limit | Kind::Error),
            Filter::Completed => kind == Kind::Completed,
        }
    }
}

#[derive(Clone)]
pub struct InboxEntry {
    /// Its computer's store, and that computer's name if it isn't this one.
    store: Entity<AppStore>,
    computer: Option<String>,
    pub thread: Thread,
    pub project_name: String,
    pub kind: Kind,
    pub summary: String,
    pub stamp: i64,
    pub read: bool,
}

/// Monotonic stamp representing the latest state of a thread for inbox read
/// tracking: if the thread updates or its PR refreshes later, it reappears.
pub fn attention_stamp(thread: &Thread) -> i64 {
    let pr_at = thread
        .pull_request
        .as_ref()
        .map_or(0, |pr| pr.refreshed_at_ms);
    thread.updated_at_ms.max(pr_at)
}

/// Whether `thread`'s current inbox state has been explicitly marked read.
pub fn is_marked_read(thread: &Thread, inbox_read: &HashMap<ThreadId, i64>) -> bool {
    inbox_read
        .get(&thread.id)
        .is_some_and(|&at| at >= attention_stamp(thread))
}

/// Classify a single thread into an inbox attention kind, if it needs attention.
pub fn classify(thread: &Thread, unread: &HashSet<ThreadId>) -> Option<(Kind, String)> {
    if thread.status == ThreadStatus::Archived {
        return None;
    }
    if thread.status == ThreadStatus::WaitingApproval {
        return Some((Kind::Approval, "Waiting for approval or answer".into()));
    }
    if let Some(pr) = &thread.pull_request
        && pr.is_open()
    {
        if pr.checks.failing > 0 {
            let n = pr.checks.failing;
            return Some((
                Kind::PullRequest,
                format!(
                    "PR #{} · {n} failing check{}",
                    pr.number,
                    if n == 1 { "" } else { "s" }
                ),
            ));
        }
        if pr.review == Some(ReviewDecision::ChangesRequested) {
            return Some((
                Kind::PullRequest,
                format!("PR #{} · Changes requested", pr.number),
            ));
        }
    }
    if thread.limit.is_some() {
        return Some((Kind::Limit, "Paused on usage limit".into()));
    }
    if thread.status == ThreadStatus::Error {
        return Some((Kind::Error, "Last turn failed".into()));
    }
    if unread.contains(&thread.id) {
        return Some((Kind::Completed, "Finished while you were away".into()));
    }
    None
}

/// Zero-allocation check used on every sidebar frame by [`attention_count`].
fn needs_attention(thread: &Thread, unread: &HashSet<ThreadId>) -> bool {
    if thread.status == ThreadStatus::Archived {
        return false;
    }
    if thread.status == ThreadStatus::WaitingApproval
        || thread.status == ThreadStatus::Error
        || thread.limit.is_some()
    {
        return true;
    }
    if let Some(pr) = &thread.pull_request
        && pr.is_open()
        && (pr.checks.failing > 0 || pr.review == Some(ReviewDecision::ChangesRequested))
    {
        return true;
    }
    unread.contains(&thread.id)
}

/// Count of unread active threads currently needing attention across all projects.
pub fn attention_count(store: &AppStore) -> usize {
    store
        .workspace
        .threads
        .iter()
        .filter(|t| needs_attention(t, &store.unread) && !is_marked_read(t, &store.inbox_read))
        .count()
}

/// Collect and sort every computer's inbox entries (unread first, then most
/// urgent, then most recent).
pub fn collect_entries(stores: &[Entity<AppStore>], cx: &App) -> Vec<InboxEntry> {
    let mut entries = Vec::new();
    let threads = stores.iter().flat_map(|entity| {
        let threads = entity.read(cx).workspace.threads.iter();
        threads.map(move |thread| (entity, thread))
    });
    for (entity, thread) in threads {
        let store = entity.read(cx);
        let Some((kind, summary)) = classify(thread, &store.unread) else {
            continue;
        };
        let project_name = store
            .workspace
            .projects
            .iter()
            .find(|p| p.id == thread.project_id)
            .map(|p| p.name.clone())
            .unwrap_or_default();
        let stamp = attention_stamp(thread);
        let read = is_marked_read(thread, &store.inbox_read);
        entries.push(InboxEntry {
            store: entity.clone(),
            computer: store.computer(),
            thread: thread.without_commands(),
            project_name,
            kind,
            summary,
            stamp,
            read,
        });
    }
    entries.sort_by(|a, b| {
        a.read
            .cmp(&b.read)
            .then_with(|| a.kind.cmp(&b.kind))
            .then_with(|| b.thread.updated_at_ms.cmp(&a.thread.updated_at_ms))
    });
    entries
}

pub struct InboxPage {
    filter: Filter,
    show_read: bool,
}

impl InboxPage {
    pub fn new() -> Self {
        Self {
            filter: Filter::All,
            show_read: false,
        }
    }

    /// Pending simple approval request on a loaded thread, if any (questions
    /// open the thread instead so the user can pick options).
    fn pending_approval(
        store: &Entity<AppStore>,
        thread_id: &ThreadId,
        cx: &App,
    ) -> Option<(loft_protocol::RequestId, String)> {
        let state = store.read(cx).threads.get(thread_id)?;
        let model = state.read(cx).model.as_ref()?;
        let req = model
            .requests
            .iter()
            .rev()
            .find(|r| r.status == RequestStatus::Open)?;
        if matches!(
            req.kind,
            RequestKind::Question | RequestKind::Plan | RequestKind::Secret
        ) {
            return None;
        }
        Some((req.id.clone(), req.title.clone()))
    }
}

impl Render for InboxPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::of(cx);
        let narrow = crate::theme::is_narrow(window);
        let all = collect_entries(&crate::windows::stores_in(window.window_handle(), cx), cx);
        let read_count = all.iter().filter(|e| e.read).count();
        let unread_entries: Vec<InboxEntry> = all.iter().filter(|e| !e.read).cloned().collect();
        let unread_total = unread_entries.len();
        // By computer: each store clears its own unread dots.
        let mut mark_all_payload: Vec<(Entity<AppStore>, crate::store::InboxItems)> = Vec::new();
        for e in &unread_entries {
            let item = (e.thread.id.clone(), e.stamp);
            match mark_all_payload.iter_mut().find(|(s, _)| *s == e.store) {
                Some((_, items)) => items.push(item),
                None => mark_all_payload.push((e.store.clone(), vec![item])),
            }
        }

        let visible_pool: Vec<InboxEntry> = if self.show_read { all } else { unread_entries };
        let total = visible_pool.len();
        let approvals_count = visible_pool
            .iter()
            .filter(|e| e.kind == Kind::Approval)
            .count();
        let issues_count = visible_pool
            .iter()
            .filter(|e| matches!(e.kind, Kind::PullRequest | Kind::Limit | Kind::Error))
            .count();
        let completed_count = visible_pool
            .iter()
            .filter(|e| e.kind == Kind::Completed)
            .count();
        let shown: Vec<InboxEntry> = visible_pool
            .into_iter()
            .filter(|e| self.filter.matches(e.kind))
            .collect();

        let filters = [
            (Filter::All, format!("All ({total})")),
            (Filter::Approvals, format!("Approvals ({approvals_count})")),
            (Filter::Issues, format!("PRs & Errors ({issues_count})")),
            (Filter::Completed, format!("Completed ({completed_count})")),
        ];
        let mut tabs = h_flex()
            .flex_wrap()
            .p(px(2.))
            .gap(px(2.))
            .rounded(px(8.))
            .bg(p.muted);
        for (f, label) in filters {
            let active = self.filter == f;
            tabs = tabs.child(
                div()
                    .id(SharedString::from(format!("inbox-filter-{label}")))
                    .px_2p5()
                    .py(px(4.))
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
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.filter = f;
                        cx.notify();
                    })),
            );
        }

        let header = v_flex()
            .px(if narrow { px(16.) } else { px(24.) })
            .pt_5()
            .pb_3()
            .gap_3()
            .border_b_1()
            .border_color(p.border)
            .child(
                h_flex()
                    .items_center()
                    .flex_wrap()
                    .gap_2()
                    .child(Icon::new(IconName::Inbox).small().text_color(p.accent))
                    .child(
                        div()
                            .flex_1()
                            .text_base()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Inbox"),
                    )
                    .when(read_count > 0, |d| {
                        let show_read = self.show_read;
                        d.child(
                            div()
                                .id("inbox-toggle-read")
                                .px_2p5()
                                .py_1()
                                .rounded(px(7.))
                                .border_1()
                                .border_color(p.border)
                                .text_xs()
                                .cursor_pointer()
                                .when(show_read, |d| {
                                    d.bg(p.selected)
                                        .text_color(p.foreground)
                                        .font_weight(FontWeight::MEDIUM)
                                })
                                .when(!show_read, |d| {
                                    d.text_color(p.muted_foreground)
                                        .hover(|d| d.bg(p.hover).text_color(p.foreground))
                                })
                                .child(if show_read {
                                    format!("Hide read ({read_count})")
                                } else {
                                    format!("Show read ({read_count})")
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.show_read = !this.show_read;
                                    cx.notify();
                                })),
                        )
                    })
                    .when(unread_total > 0, |d| {
                        let payload = mark_all_payload.clone();
                        d.child(
                            h_flex()
                                .id("inbox-mark-all-read")
                                .gap_1()
                                .items_center()
                                .px_2p5()
                                .py_1()
                                .rounded(px(7.))
                                .border_1()
                                .border_color(p.border)
                                .text_xs()
                                .text_color(p.muted_foreground)
                                .cursor_pointer()
                                .hover(|d| d.bg(p.hover).text_color(p.foreground))
                                .child(Icon::new(IconName::Check).xsmall())
                                .child("Mark all read")
                                .on_click(move |_, _, cx| {
                                    crate::store::mark_all_inbox_read(payload.clone(), cx)
                                }),
                        )
                    }),
            )
            .child(h_flex().child(tabs));

        let mut list = v_flex()
            .id("inbox-list")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .px(if narrow { px(16.) } else { px(24.) })
            .py_4()
            .gap_2();

        if shown.is_empty() {
            list =
                list.child(
                    v_flex()
                        .flex_1()
                        .py_12()
                        .items_center()
                        .justify_center()
                        .gap_2()
                        .child(Icon::new(IconName::Check).large().text_color(p.success))
                        .child(div().text_sm().font_weight(FontWeight::MEDIUM).child(
                            if total == 0 {
                                "All caught up"
                            } else {
                                "Nothing in this filter"
                            },
                        ))
                        .child(div().text_xs().text_color(p.muted_foreground).child(
                            "Approvals, failing PRs, errors, and finished threads appear here.",
                        )),
                );
        } else {
            for entry in shown {
                let tid = entry.thread.id.clone();
                let tid_open = tid.clone();
                let store = entry.store.clone();
                let (store_a, store_d, store_un, store_read, store_open) = (
                    store.clone(),
                    store.clone(),
                    store.clone(),
                    store.clone(),
                    store.clone(),
                );
                let (badge_icon, badge_col, badge_text) = match entry.kind {
                    Kind::Approval => (IconName::ShieldAlert, p.warning, "Approval"),
                    Kind::PullRequest => (IconName::GitPullRequest, p.danger, "Pull request"),
                    Kind::Limit => (IconName::Clock, p.warning, "Usage limit"),
                    Kind::Error => (IconName::CircleAlert, p.danger, "Failed"),
                    Kind::Completed => (IconName::Check, p.success, "Completed"),
                };
                let approval = if entry.kind == Kind::Approval {
                    Self::pending_approval(&store, &tid, cx)
                } else {
                    None
                };
                let summary = approval
                    .as_ref()
                    .map(|(_, title)| format!("Approve: {title}"))
                    .unwrap_or_else(|| entry.summary.clone());
                let pr_opt: Option<PullRequest> = if entry.kind == Kind::PullRequest {
                    entry.thread.pull_request.clone()
                } else {
                    None
                };

                let mut actions = h_flex().gap_1p5().items_center().flex_wrap().flex_none();
                if let Some((req_id, _)) = approval {
                    let tid_a = tid.clone();
                    let rid_a = req_id.clone();
                    let tid_d = tid.clone();
                    let rid_d = req_id;
                    actions = actions
                        .child(
                            div()
                                .id(SharedString::from(format!(
                                    "inbox-approve-{}",
                                    tid.as_str()
                                )))
                                .px_2p5()
                                .py_1()
                                .rounded(px(6.))
                                .bg(p.accent)
                                .text_color(p.accent_foreground)
                                .text_xs()
                                .font_weight(FontWeight::MEDIUM)
                                .cursor_pointer()
                                .hover(|d| d.opacity(0.9))
                                .child("Approve")
                                .claims_press()
                                .on_click(cx.listener(move |_, _, _, cx| {
                                    cx.stop_propagation();
                                    store_a.update(cx, |s, cx| {
                                        s.respond(
                                            tid_a.clone(),
                                            rid_a.clone(),
                                            DecisionKind::AllowOnce,
                                            cx,
                                        );
                                    });
                                })),
                        )
                        .child(
                            div()
                                .id(SharedString::from(format!("inbox-deny-{}", tid.as_str())))
                                .px_2()
                                .py_1()
                                .rounded(px(6.))
                                .border_1()
                                .border_color(p.border)
                                .text_xs()
                                .text_color(p.muted_foreground)
                                .cursor_pointer()
                                .hover(|d| d.bg(p.hover).text_color(p.danger))
                                .child("Deny")
                                .claims_press()
                                .on_click(cx.listener(move |_, _, _, cx| {
                                    cx.stop_propagation();
                                    store_d.update(cx, |s, cx| {
                                        s.respond(
                                            tid_d.clone(),
                                            rid_d.clone(),
                                            DecisionKind::Deny,
                                            cx,
                                        );
                                    });
                                })),
                        );
                }
                if let Some(pr) = pr_opt {
                    let store_pr = store.clone();
                    let tid_pr = tid.clone();
                    actions = actions.child(
                        div()
                            .id(SharedString::from(format!("inbox-pr-{}", tid.as_str())))
                            .px_2p5()
                            .py_1()
                            .rounded(px(6.))
                            .bg(p.danger.opacity(0.14))
                            .text_color(p.danger)
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .cursor_pointer()
                            .hover(|d| d.bg(p.danger.opacity(0.22)))
                            .child("Inspect PR")
                            .claims_press()
                            .on_click(move |_, window, cx| {
                                cx.stop_propagation();
                                crate::pull_request::open_dialog(
                                    store_pr.clone(),
                                    tid_pr.clone(),
                                    Some(pr.clone()),
                                    window,
                                    cx,
                                );
                            }),
                    );
                }

                // Every row can be marked read (or unread when showing read items).
                if entry.read {
                    let tid_un = tid.clone();
                    actions = actions.child(
                        div()
                            .id(SharedString::from(format!("inbox-unread-{}", tid.as_str())))
                            .px_2()
                            .py_1()
                            .rounded(px(6.))
                            .border_1()
                            .border_color(p.border)
                            .text_xs()
                            .text_color(p.muted_foreground)
                            .cursor_pointer()
                            .hover(|d| d.bg(p.hover).text_color(p.foreground))
                            .child("Mark unread")
                            .claims_press()
                            .on_click(cx.listener(move |_, _, _, cx| {
                                cx.stop_propagation();
                                store_un.update(cx, |s, cx| {
                                    s.mark_inbox_unread(&tid_un, cx);
                                });
                            })),
                    );
                } else {
                    let tid_read = tid.clone();
                    let stamp = entry.stamp;
                    actions = actions.child(
                        h_flex()
                            .id(SharedString::from(format!("inbox-read-{}", tid.as_str())))
                            .gap_1()
                            .items_center()
                            .px_2()
                            .py_1()
                            .rounded(px(6.))
                            .border_1()
                            .border_color(p.border)
                            .text_xs()
                            .text_color(p.muted_foreground)
                            .cursor_pointer()
                            .hover(|d| d.bg(p.hover).text_color(p.foreground))
                            .child(Icon::new(IconName::Check).xsmall())
                            .child("Mark read")
                            .claims_press()
                            .on_click(cx.listener(move |_, _, _, cx| {
                                cx.stop_propagation();
                                store_read.update(cx, |s, cx| {
                                    s.mark_inbox_read(tid_read.clone(), stamp, cx);
                                });
                            })),
                    );
                }

                let icon_box = div()
                    .flex_none()
                    .size(px(30.))
                    .rounded(px(8.))
                    .bg(badge_col.opacity(0.14))
                    .text_color(badge_col)
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(Icon::new(badge_icon).small());
                let details = v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap(px(2.))
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .min_w_0()
                            .child(
                                div()
                                    .min_w_0()
                                    .text_sm()
                                    .font_weight(FontWeight::MEDIUM)
                                    .truncate()
                                    .child(entry.thread.title.clone()),
                            )
                            .when(!entry.project_name.is_empty(), |d| {
                                d.child(
                                    div()
                                        .flex_none()
                                        .px_1p5()
                                        .py(px(1.))
                                        .rounded(px(5.))
                                        .bg(p.muted)
                                        .text_size(px(11.))
                                        .text_color(p.muted_foreground)
                                        .child(entry.project_name.clone()),
                                )
                            })
                            .children(entry.computer.clone().map(|name| {
                                crate::workspace::computer_tag(name, true, &p).text_size(px(11.))
                            }))
                            .child(
                                div()
                                    .flex_none()
                                    .text_size(px(11.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(badge_col)
                                    .child(badge_text),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.muted_foreground)
                            .truncate()
                            .child(summary),
                    );
                if narrow {
                    list = list.child(
                        v_flex()
                            .id(SharedString::from(format!("inbox-row-{}", tid.as_str())))
                            .p_3()
                            .gap_2p5()
                            .rounded(px(10.))
                            .border_1()
                            .border_color(p.border)
                            .bg(p.elevated)
                            .when(entry.read, |d| d.opacity(0.6))
                            .cursor_pointer()
                            .hover(|d| d.bg(p.hover))
                            .on_click(cx.listener(move |_, _, _, cx| {
                                store_open
                                    .update(cx, |s, cx| s.select_thread(tid_open.clone(), cx));
                            }))
                            .child(
                                h_flex()
                                    .gap_2p5()
                                    .items_center()
                                    .child(icon_box)
                                    .child(details),
                            )
                            .child(actions),
                    );
                } else {
                    list = list.child(
                        h_flex()
                            .id(SharedString::from(format!("inbox-row-{}", tid.as_str())))
                            .p_3()
                            .gap_3()
                            .items_center()
                            .rounded(px(10.))
                            .border_1()
                            .border_color(p.border)
                            .bg(p.elevated)
                            .when(entry.read, |d| d.opacity(0.6))
                            .cursor_pointer()
                            .hover(|d| d.bg(p.hover))
                            .on_click(cx.listener(move |_, _, _, cx| {
                                store_open
                                    .update(cx, |s, cx| s.select_thread(tid_open.clone(), cx));
                            }))
                            .child(icon_box)
                            .child(details)
                            .child(actions),
                    );
                }
            }
        }

        v_flex()
            .size_full()
            .bg(p.background)
            .child(header)
            .child(list)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use loft_protocol::{
        HarnessId, ProjectId, PullRequestChecks, PullRequestState, ThreadWorkspace,
    };

    fn thread(id: &str, status: ThreadStatus) -> Thread {
        Thread {
            id: ThreadId(id.into()),
            project_id: ProjectId("p".into()),
            title: format!("Thread {id}"),
            harness: HarnessId::claude(),
            cwd: "/tmp".into(),
            model: None,
            permission_mode: None,
            effort: None,
            native_session_id: None,
            status,
            created_at_ms: 0,
            updated_at_ms: 1000,
            workspace: ThreadWorkspace::Local,
            parent: None,
            slash_commands: Vec::new(),
            command_info: Vec::new(),
            started_at_ms: None,
            draft: None,
            waiting_on: Vec::new(),
            limit: None,
            automation_id: None,
            pull_request: None,
            landed: false,
            suggestion: None,
            handover: None,
            harness_sessions: Default::default(),
        }
    }

    #[test]
    fn classifies_threads_by_priority() {
        let mut unread = HashSet::new();
        let t_idle = thread("idle", ThreadStatus::Idle);
        assert!(classify(&t_idle, &unread).is_none());

        unread.insert(t_idle.id.clone());
        assert_eq!(classify(&t_idle, &unread).unwrap().0, Kind::Completed);

        let t_app = thread("app", ThreadStatus::WaitingApproval);
        assert_eq!(classify(&t_app, &unread).unwrap().0, Kind::Approval);

        let mut t_pr = thread("pr", ThreadStatus::Idle);
        t_pr.pull_request = Some(PullRequest {
            number: 9,
            url: "https://github.com/a/b/pull/9".into(),
            title: "Fix".into(),
            state: PullRequestState::Open,
            checks: PullRequestChecks {
                passing: 1,
                failing: 2,
                pending: 0,
            },
            review: None,
            head: None,
            refreshed_at_ms: 0,
        });
        assert_eq!(classify(&t_pr, &unread).unwrap().0, Kind::PullRequest);

        let t_arch = thread("arch", ThreadStatus::Archived);
        unread.insert(t_arch.id.clone());
        assert!(classify(&t_arch, &unread).is_none());
    }

    #[test]
    fn mark_read_suppresses_until_thread_updates() {
        let mut t = thread("lim", ThreadStatus::Error);
        t.updated_at_ms = 5000;
        let mut read = HashMap::new();
        assert!(!is_marked_read(&t, &read));

        read.insert(t.id.clone(), attention_stamp(&t));
        assert!(is_marked_read(&t, &read));

        // When the thread updates later, it automatically becomes unread again.
        t.updated_at_ms = 6000;
        assert!(!is_marked_read(&t, &read));
    }
}

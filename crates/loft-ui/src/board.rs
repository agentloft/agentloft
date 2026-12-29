//! Kanban Board view for threads: groups all non-archived threads across
//! projects into four live columns — Active, Needs Input, In Review, and
//! Ready/Done — with 1-click navigation, PR inspection, and quick archiving.

use crate::press::ClaimsPress as _;
use crate::spinner::Spinner;
use crate::store::AppStore;
use crate::theme::Palette;
use gpui_kit::assets::IconName;
use gpui_kit::component::{Icon, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    Context, Entity, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, Render,
    SharedString, StatefulInteractiveElement as _, Styled as _, Window, div,
    prelude::FluentBuilder as _, px,
};
use loft_protocol::{
    ProjectId, PullRequestState, ReviewDecision, Thread, ThreadStatus, ThreadWorkspace,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Column {
    Active,
    NeedsInput,
    InReview,
    Done,
}

impl Column {
    pub const ALL: [Column; 4] = [
        Column::Active,
        Column::NeedsInput,
        Column::InReview,
        Column::Done,
    ];

    fn title(self) -> &'static str {
        match self {
            Column::Active => "Active",
            Column::NeedsInput => "Needs Input",
            Column::InReview => "In Review",
            Column::Done => "Ready / Done",
        }
    }
}

/// Place a non-archived thread into its Kanban column.
pub fn column_for(thread: &Thread) -> Option<Column> {
    if thread.status == ThreadStatus::Archived {
        return None;
    }
    if thread.status == ThreadStatus::WaitingApproval
        || thread.status == ThreadStatus::Error
        || thread.limit.is_some()
    {
        return Some(Column::NeedsInput);
    }
    if thread.status == ThreadStatus::Running || thread.is_waiting() {
        return Some(Column::Active);
    }
    if let Some(pr) = &thread.pull_request
        && pr.is_open()
    {
        return Some(Column::InReview);
    }
    if matches!(thread.workspace, ThreadWorkspace::Worktree { .. }) && !thread.landed {
        return Some(Column::InReview);
    }
    Some(Column::Done)
}

pub struct BoardPage {
    project_filter: Option<ProjectId>,
}

/// One thread on the board.
struct Card {
    /// Its computer's store, and that computer's name if it isn't this one.
    store: Entity<AppStore>,
    computer: Option<String>,
    thread: Thread,
    project: String,
    unread: bool,
}

impl BoardPage {
    pub fn new() -> Self {
        Self {
            project_filter: None,
        }
    }
}

impl Render for BoardPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::of(cx);
        let narrow = crate::theme::is_narrow(window);
        let mobile_col_w = (f32::from(window.viewport_size().width) - 48.).clamp(240., 320.);
        // Every computer's.
        let stores = crate::windows::stores_in(window.window_handle(), cx);
        let mut projects: Vec<(ProjectId, String, Option<String>)> = Vec::new();
        for store in &stores {
            let store = store.read(cx);
            projects.extend(
                store
                    .workspace
                    .projects
                    .iter()
                    .filter(|pr| !store.is_chats(pr))
                    .map(|pr| (pr.id.clone(), pr.name.clone(), store.computer())),
            );
        }

        let mut cols: [Vec<Card>; 4] = Default::default();
        let threads = stores.iter().flat_map(|entity| {
            let threads = entity.read(cx).workspace.threads.iter();
            threads.map(move |thread| (entity, thread))
        });
        for (entity, thread) in threads {
            let store = entity.read(cx);
            if let Some(filter) = &self.project_filter
                && &thread.project_id != filter
            {
                continue;
            }
            if !thread.is_started() && thread.pull_request.is_none() {
                continue;
            }
            let Some(col) = column_for(thread) else {
                continue;
            };
            let proj_name = store
                .workspace
                .projects
                .iter()
                .find(|pr| pr.id == thread.project_id)
                .map(|pr| pr.name.clone())
                .unwrap_or_default();
            let unread = store.unread.contains(&thread.id);
            let idx = match col {
                Column::Active => 0,
                Column::NeedsInput => 1,
                Column::InReview => 2,
                Column::Done => 3,
            };
            cols[idx].push(Card {
                store: entity.clone(),
                computer: store.computer(),
                thread: thread.without_commands(),
                project: proj_name,
                unread,
            });
        }
        for col in &mut cols {
            col.sort_by_key(|a| std::cmp::Reverse(a.thread.updated_at_ms));
        }

        // Project filter strip.
        let mut filter_bar = h_flex().gap_1().items_center().flex_wrap();
        let all_active = self.project_filter.is_none();
        filter_bar = filter_bar.child(
            div()
                .id("board-filter-all")
                .px_2p5()
                .py(px(3.))
                .rounded(px(6.))
                .text_xs()
                .cursor_pointer()
                .when(all_active, |d| {
                    d.bg(p.selected)
                        .text_color(p.foreground)
                        .font_weight(FontWeight::MEDIUM)
                })
                .when(!all_active, |d| {
                    d.text_color(p.muted_foreground)
                        .hover(|d| d.bg(p.hover).text_color(p.foreground))
                })
                .child("All projects")
                .on_click(cx.listener(|this, _, _, cx| {
                    this.project_filter = None;
                    cx.notify();
                })),
        );
        for (pid, name, computer) in projects {
            let active = self.project_filter.as_ref() == Some(&pid);
            let pid_click = pid.clone();
            filter_bar = filter_bar.child(
                div()
                    .id(SharedString::from(format!("board-filter-{}", pid.as_str())))
                    .px_2p5()
                    .py(px(3.))
                    .rounded(px(6.))
                    .text_xs()
                    .cursor_pointer()
                    .when(active, |d| {
                        d.bg(p.selected)
                            .text_color(p.foreground)
                            .font_weight(FontWeight::MEDIUM)
                    })
                    .when(!active, |d| {
                        d.text_color(p.muted_foreground)
                            .hover(|d| d.bg(p.hover).text_color(p.foreground))
                    })
                    .flex()
                    .gap_1p5()
                    .items_center()
                    .child(name)
                    .children(computer.map(|c| crate::workspace::computer_tag(c, true, &p)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.project_filter = Some(pid_click.clone());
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
                    .gap_2()
                    .child(Icon::new(IconName::Columns3).small().text_color(p.accent))
                    .child(
                        div()
                            .flex_1()
                            .text_base()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Board"),
                    ),
            )
            .child(filter_bar);

        let mut grid = h_flex()
            .id("board-columns")
            .flex_1()
            .min_h_0()
            .overflow_x_scroll()
            .p(if narrow { px(12.) } else { px(16.) })
            .gap_3()
            .items_start();

        for (col_ix, col_kind) in Column::ALL.into_iter().enumerate() {
            let items = &cols[col_ix];
            let accent = match col_kind {
                Column::Active => p.accent,
                Column::NeedsInput => p.warning,
                Column::InReview => p.info,
                Column::Done => p.success,
            };

            let mut col_el = v_flex()
                .map(|d| {
                    if narrow {
                        d.flex_none().w(px(mobile_col_w))
                    } else {
                        d.flex_1().min_w(px(240.))
                    }
                })
                .h_full()
                .rounded(px(10.))
                .bg(p.sidebar)
                .border_1()
                .border_color(p.border)
                .overflow_hidden()
                .child(
                    h_flex()
                        .px_3()
                        .py_2p5()
                        .gap_2()
                        .items_center()
                        .border_b_1()
                        .border_color(p.border)
                        .child(div().size(px(8.)).rounded_full().bg(accent))
                        .child(
                            div()
                                .flex_1()
                                .text_xs()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(col_kind.title()),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(p.faint_foreground)
                                .child(items.len().to_string()),
                        ),
                );

            let mut cards = v_flex()
                .id(SharedString::from(format!("board-col-{col_ix}")))
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .p_2()
                .gap_2();

            if items.is_empty() {
                cards = cards.child(
                    div()
                        .py_6()
                        .px_2()
                        .text_xs()
                        .text_color(p.faint_foreground)
                        .child("No threads"),
                );
            } else {
                for card in items.iter().take(40) {
                    let (thread, proj_name, unread) = (&card.thread, &card.project, &card.unread);
                    let (store_open, store_arch) = (card.store.clone(), card.store.clone());
                    let tid = thread.id.clone();
                    let tid_open = tid.clone();
                    let tid_arch = tid.clone();
                    let running = thread.status == ThreadStatus::Running || thread.is_waiting();
                    let status_note = if thread.status == ThreadStatus::WaitingApproval {
                        Some(("Approval needed", p.warning))
                    } else if thread.limit.is_some() {
                        Some(("Usage limit", p.warning))
                    } else if thread.status == ThreadStatus::Error {
                        Some(("Failed", p.danger))
                    } else if let Some(pr) = &thread.pull_request {
                        if pr.state == PullRequestState::Merged {
                            Some(("Merged", p.info))
                        } else if pr.checks.failing > 0 {
                            Some(("CI failing", p.danger))
                        } else if pr.review == Some(ReviewDecision::ChangesRequested) {
                            Some(("Changes requested", p.warning))
                        } else if pr.review == Some(ReviewDecision::Approved) {
                            Some(("Approved", p.success))
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    let pr_opt = thread.pull_request.clone();
                    let store_pr = card.store.clone();
                    let tid_pr = tid.clone();

                    cards = cards.child(
                        v_flex()
                            .id(SharedString::from(format!("board-card-{}", tid.as_str())))
                            .p_2p5()
                            .gap_1p5()
                            .rounded(px(8.))
                            .bg(p.background)
                            .border_1()
                            .border_color(p.border)
                            .cursor_pointer()
                            .hover(|d| d.border_color(p.accent.opacity(0.6)))
                            .on_click(cx.listener(move |_, _, _, cx| {
                                store_open
                                    .update(cx, |s, cx| s.select_thread(tid_open.clone(), cx));
                            }))
                            .child(
                                h_flex()
                                    .gap_1p5()
                                    .items_start()
                                    .when(running, |d| {
                                        d.child(Spinner::new().xsmall().color(p.accent))
                                    })
                                    .when(*unread && !running, |d| {
                                        d.child(
                                            div()
                                                .mt(px(4.))
                                                .size(px(6.))
                                                .rounded_full()
                                                .bg(p.accent),
                                        )
                                    })
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .text_xs()
                                            .font_weight(FontWeight::MEDIUM)
                                            .child(thread.title.clone()),
                                    )
                                    .child(
                                        div()
                                            .id(SharedString::from(format!(
                                                "board-arch-{}",
                                                tid.as_str()
                                            )))
                                            .p(px(2.))
                                            .rounded(px(4.))
                                            .text_color(p.faint_foreground)
                                            .hover(|d| d.bg(p.hover).text_color(p.foreground))
                                            .child(Icon::new(IconName::Archive).xsmall())
                                            .tooltip(|window, cx| {
                                                gpui_kit::component::tooltip::Tooltip::new(
                                                    "Archive thread",
                                                )
                                                .build(window, cx)
                                            })
                                            .claims_press()
                                            .on_click(cx.listener(move |_, _, _, cx| {
                                                cx.stop_propagation();
                                                store_arch.update(cx, |s, cx| {
                                                    s.archive_thread(tid_arch.clone(), false, cx)
                                                });
                                            })),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .gap_1p5()
                                    .items_center()
                                    .flex_wrap()
                                    .when(!proj_name.is_empty(), |d| {
                                        d.child(
                                            div()
                                                .px_1p5()
                                                .py(px(1.))
                                                .rounded(px(4.))
                                                .bg(p.muted)
                                                .text_size(px(10.))
                                                .text_color(p.muted_foreground)
                                                .child(proj_name.clone()),
                                        )
                                    })
                                    .children(card.computer.clone().map(|name| {
                                        crate::workspace::computer_tag(name, true, &p)
                                            .text_size(px(10.))
                                    }))
                                    .child(
                                        div()
                                            .text_size(px(10.))
                                            .text_color(p.faint_foreground)
                                            .child(crate::workspace::harness_name(&thread.harness)),
                                    )
                                    .when_some(pr_opt, |d, pr| {
                                        let col = crate::pull_request::color(
                                            crate::pull_request::tone(&pr),
                                            &p,
                                        );
                                        d.child(
                                            div()
                                                .id(SharedString::from(format!(
                                                    "board-pr-{}",
                                                    tid_pr.as_str()
                                                )))
                                                .px_1p5()
                                                .py(px(1.))
                                                .rounded(px(4.))
                                                .bg(col.opacity(0.14))
                                                .text_size(px(10.))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(col)
                                                .cursor_pointer()
                                                .child(format!("#{}", pr.number))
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
                                        )
                                    })
                                    .when_some(status_note, |d, (lbl, col)| {
                                        d.child(
                                            div()
                                                .text_size(px(10.))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(col)
                                                .child(lbl),
                                        )
                                    }),
                            ),
                    );
                }
            }
            col_el = col_el.child(cards);
            grid = grid.child(col_el);
        }

        v_flex()
            .size_full()
            .bg(p.background)
            .child(header)
            .child(grid)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use loft_protocol::{HarnessId, PullRequest, PullRequestChecks, ThreadId};

    fn thread(status: ThreadStatus) -> Thread {
        Thread {
            id: ThreadId::new(),
            project_id: ProjectId("p".into()),
            title: "t".into(),
            harness: HarnessId::claude(),
            cwd: "/tmp".into(),
            model: None,
            permission_mode: None,
            effort: None,
            native_session_id: None,
            status,
            created_at_ms: 0,
            updated_at_ms: 0,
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
    fn maps_threads_into_kanban_columns() {
        assert_eq!(
            column_for(&thread(ThreadStatus::Running)),
            Some(Column::Active)
        );
        assert_eq!(
            column_for(&thread(ThreadStatus::WaitingApproval)),
            Some(Column::NeedsInput)
        );
        assert_eq!(
            column_for(&thread(ThreadStatus::Error)),
            Some(Column::NeedsInput)
        );
        assert_eq!(column_for(&thread(ThreadStatus::Idle)), Some(Column::Done));
        assert_eq!(column_for(&thread(ThreadStatus::Archived)), None);

        let mut with_pr = thread(ThreadStatus::Idle);
        with_pr.pull_request = Some(PullRequest {
            number: 5,
            url: "https://github.com/a/b/pull/5".into(),
            title: "feat".into(),
            state: PullRequestState::Open,
            checks: PullRequestChecks::default(),
            review: None,
            head: None,
            refreshed_at_ms: 0,
        });
        assert_eq!(column_for(&with_pr), Some(Column::InReview));
    }
}

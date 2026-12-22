//! GitHub Issues kickstart picker: browse/search open GitHub issues for the
//! active project and start a new (worktree) thread pre-loaded with the issue
//! context and an instruction to reference `Closes #<number>` in the PR.

use crate::spinner::Spinner;
use crate::store::{AppStore, request_in};
use crate::theme::Palette;
use gpui_kit::assets::IconName;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{Icon, Sizable as _, WindowExt as _, h_flex, v_flex};
use gpui_kit::{
    App, AppContext as _, Context, Entity, Focusable as _, FontWeight, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, ScrollHandle, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, div,
    prelude::FluentBuilder as _, px,
};
use loft_protocol::{GitHubIssue, ProjectId, Request, Response};

/// Build the kickoff prompt sent when starting a thread from a GitHub issue.
pub fn issue_prompt(issue: &GitHubIssue) -> String {
    let mut out = format!(
        "Work on GitHub issue #{}: {}\nURL: {}",
        issue.number, issue.title, issue.url
    );
    if !issue.labels.is_empty() {
        out.push_str(&format!("\nLabels: {}", issue.labels.join(", ")));
    }
    if !issue.body.trim().is_empty() {
        out.push_str("\n\nIssue description:\n");
        out.push_str(issue.body.trim());
    }
    out.push_str(&format!(
        "\n\nInvestigate the codebase, implement a clean fix/feature with tests, and include `Closes #{}` in the pull request description.",
        issue.number
    ));
    out
}

/// Open the GitHub Issues picker dialog for `project_id`.
pub fn open(
    store: Entity<AppStore>,
    project_id: ProjectId,
    project_name: String,
    window: &mut Window,
    cx: &mut App,
) {
    let view = cx.new(|cx| IssuePickerView::new(store, project_id, project_name, window, cx));
    let focus = view.read(cx).search.read(cx).focus_handle(cx);
    window.open_dialog(cx, move |dialog, window, _| {
        let narrow = crate::theme::is_narrow(window);
        dialog
            .w(crate::theme::dialog_width(window, 640.))
            .p_0()
            .overflow_hidden()
            .margin_top(px(if narrow { 24. } else { 72. }))
            .close_button(false)
            .child(view.clone())
    });
    window.focus(&focus, cx);
}

struct IssuePickerView {
    store: Entity<AppStore>,
    project_id: ProjectId,
    project_name: String,
    search: Entity<InputState>,
    query: String,
    issues: Vec<GitHubIssue>,
    loading: bool,
    error: Option<String>,
    use_worktree: bool,
    highlighted: usize,
    scroll: ScrollHandle,
    search_seq: u64,
    _subs: Vec<Subscription>,
}

impl IssuePickerView {
    fn new(
        store: Entity<AppStore>,
        project_id: ProjectId,
        project_name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search GitHub issues…"));
        let sub = cx.subscribe_in(&search, window, |this, state, event, _, cx| {
            if matches!(event, InputEvent::Change) {
                this.query = state.read(cx).value().to_lowercase();
                this.highlighted = 0;
                this.schedule_remote_search(cx);
                cx.notify();
            }
        });
        let mut this = Self {
            store,
            project_id,
            project_name,
            search,
            query: String::new(),
            issues: Vec::new(),
            loading: false,
            error: None,
            use_worktree: true,
            highlighted: 0,
            scroll: ScrollHandle::new(),
            search_seq: 0,
            _subs: vec![sub],
        };
        this.fetch(None, cx);
        this
    }

    fn schedule_remote_search(&mut self, cx: &mut Context<Self>) {
        self.search_seq = self.search_seq.wrapping_add(1);
        let seq = self.search_seq;
        let query = self.query.trim().to_owned();
        cx.spawn(async move |weak, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(320))
                .await;
            let _ = weak.update(cx, |this, cx| {
                if this.search_seq != seq {
                    return;
                }
                let q = (query.chars().count() >= 2).then_some(query);
                this.fetch(q, cx);
            });
        })
        .detach();
    }

    fn fetch(&mut self, remote_query: Option<String>, cx: &mut Context<Self>) {
        self.loading = true;
        self.error = None;
        cx.notify();
        let req = Request::ListIssues {
            project_id: self.project_id.clone(),
            query: remote_query,
            limit: Some(40),
        };
        request_in(&self.store, req, cx, |this, res, cx| {
            this.loading = false;
            match res {
                Ok(Response::Issues { issues }) => {
                    this.issues = issues;
                }
                Ok(other) => {
                    this.error = Some(format!("unexpected response: {other:?}"));
                }
                Err(err) => {
                    this.error = Some(err.message);
                }
            }
            cx.notify();
        });
    }

    fn filtered(&self) -> Vec<&GitHubIssue> {
        if self.query.is_empty() {
            return self.issues.iter().collect();
        }
        let q = &self.query;
        self.issues
            .iter()
            .filter(|issue| {
                issue.title.to_lowercase().contains(q)
                    || issue.number.to_string().contains(q)
                    || issue.labels.iter().any(|l| l.to_lowercase().contains(q))
                    || issue.author.to_lowercase().contains(q)
            })
            .collect()
    }

    fn move_by(&mut self, delta: isize, cx: &mut Context<Self>) {
        let n = self.filtered().len() as isize;
        if n > 0 {
            self.highlighted = (self.highlighted as isize + delta).rem_euclid(n) as usize;
            self.scroll.scroll_to_item(self.highlighted);
            cx.notify();
        }
    }

    fn start_issue(&self, issue: GitHubIssue, window: &mut Window, cx: &mut Context<Self>) {
        let Some(client) = self.store.read(cx).client() else {
            return;
        };
        let store = self.store.clone();
        let project_id = self.project_id.clone();
        let harness = store.read(cx).default_harness.clone();
        let use_worktree = self.use_worktree;
        let title = format!("#{} · {}", issue.number, issue.title);
        let prompt = issue_prompt(&issue);

        window.close_dialog(cx);
        cx.spawn(async move |_, cx| {
            let Ok(Response::Thread { thread }) = client
                .request(Request::CreateThread {
                    project_id,
                    harness,
                    title: Some(title),
                })
                .await
            else {
                return;
            };
            let tid = thread.id.clone();
            if use_worktree {
                let _ = client
                    .request(Request::SetThreadWorkspace {
                        thread_id: tid.clone(),
                        worktree: true,
                        base: None,
                    })
                    .await;
            }
            store.update(cx, |s, cx| {
                s.select_thread(tid.clone(), cx);
                s.send_message(tid, prompt, Vec::new(), cx);
            });
        })
        .detach();
    }
}

impl Render for IssuePickerView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        use gpui_kit::component::input::{Enter, Escape, MoveDown, MoveUp};
        let p = Palette::of(cx);
        let rows: Vec<GitHubIssue> = self.filtered().into_iter().cloned().collect();
        if self.highlighted >= rows.len() {
            self.highlighted = rows.len().saturating_sub(1);
        }

        let header = h_flex()
            .px_4()
            .py_3()
            .gap_2()
            .items_center()
            .border_b_1()
            .border_color(p.border)
            .child(Icon::new(IconName::CircleDot).small().text_color(p.success))
            .child(
                div()
                    .flex_1()
                    .text_sm()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(format!("GitHub Issues · {}", self.project_name)),
            )
            .child(
                h_flex()
                    .gap_1p5()
                    .items_center()
                    .text_xs()
                    .text_color(p.muted_foreground)
                    .child("Worktree")
                    .child(
                        Switch::new("issue-worktree-switch")
                            .checked(self.use_worktree)
                            .small()
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                this.use_worktree = *checked;
                                cx.notify();
                            })),
                    ),
            )
            .child(
                div()
                    .id("issue-picker-refresh")
                    .p_1p5()
                    .rounded(px(6.))
                    .cursor_pointer()
                    .text_color(p.muted_foreground)
                    .hover(|d| d.bg(p.hover).text_color(p.foreground))
                    .child(Icon::new(IconName::RefreshCw).xsmall())
                    .on_click(cx.listener(|this, _, _, cx| {
                        let q =
                            (!this.query.trim().is_empty()).then(|| this.query.trim().to_owned());
                        this.fetch(q, cx);
                    })),
            )
            .child(
                div()
                    .id("issue-picker-close")
                    .p_1p5()
                    .rounded(px(6.))
                    .cursor_pointer()
                    .text_color(p.muted_foreground)
                    .hover(|d| d.bg(p.hover).text_color(p.foreground))
                    .child(Icon::new(IconName::X).xsmall())
                    .on_click(|_, window, cx| window.close_dialog(cx)),
            );

        let search_bar = div()
            .px_3()
            .py_2()
            .border_b_1()
            .border_color(p.border)
            .child(Input::new(&self.search));

        let mut list = v_flex()
            .id("issue-picker-list")
            .max_h(px(380.))
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .p_2()
            .gap_1();

        if self.loading && self.issues.is_empty() {
            list = list.child(
                v_flex()
                    .h(px(180.))
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .child(Spinner::new().color(p.muted_foreground))
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.muted_foreground)
                            .child("Loading open issues from GitHub…"),
                    ),
            );
        } else if let Some(err) = &self.error {
            list = list.child(
                v_flex()
                    .p_6()
                    .items_center()
                    .gap_2()
                    .child(Icon::new(IconName::CircleAlert).text_color(p.danger))
                    .child(div().text_sm().text_color(p.danger).child(err.clone())),
            );
        } else if rows.is_empty() {
            list = list.child(div().p_6().text_sm().text_color(p.faint_foreground).child(
                if self.query.is_empty() {
                    "No open issues found in this repository."
                } else {
                    "No issues match your filter."
                },
            ));
        } else {
            for (ix, issue) in rows.iter().enumerate() {
                let active = ix == self.highlighted;
                let picked = issue.clone();
                let preview = issue
                    .body
                    .lines()
                    .map(str::trim)
                    .find(|l| !l.is_empty())
                    .unwrap_or("")
                    .chars()
                    .take(110)
                    .collect::<String>();
                list = list.child(
                    v_flex()
                        .id(SharedString::from(format!("gh-issue-{}", issue.number)))
                        .px_3()
                        .py_2()
                        .rounded(px(8.))
                        .gap_1()
                        .cursor_pointer()
                        .when(active, |d| d.bg(p.selected))
                        .when(!active, |d| d.hover(|d| d.bg(p.hover)))
                        .child(
                            h_flex()
                                .gap_2()
                                .items_center()
                                .child(
                                    div()
                                        .flex_none()
                                        .text_xs()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(p.success)
                                        .child(format!("#{}", issue.number)),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text_sm()
                                        .font_weight(FontWeight::MEDIUM)
                                        .child(issue.title.clone()),
                                )
                                .when(!issue.author.is_empty(), |d| {
                                    d.child(
                                        div()
                                            .flex_none()
                                            .text_xs()
                                            .text_color(p.faint_foreground)
                                            .child(format!("@{}", issue.author)),
                                    )
                                }),
                        )
                        .when(!issue.labels.is_empty(), |d| {
                            let mut labels = h_flex().gap_1().flex_wrap();
                            for label in issue.labels.iter().take(5) {
                                labels = labels.child(
                                    div()
                                        .px_1p5()
                                        .py(px(1.))
                                        .rounded(px(5.))
                                        .bg(p.muted)
                                        .text_size(px(11.))
                                        .text_color(p.muted_foreground)
                                        .child(label.clone()),
                                );
                            }
                            d.child(labels)
                        })
                        .when(!preview.is_empty(), |d| {
                            d.child(
                                div()
                                    .text_xs()
                                    .text_color(p.muted_foreground)
                                    .truncate()
                                    .child(preview),
                            )
                        })
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.start_issue(picked.clone(), window, cx);
                        })),
                );
            }
        }

        let rows_enter = rows.clone();
        v_flex()
            .bg(p.background)
            .capture_action(cx.listener(|this, _: &MoveDown, _, cx| this.move_by(1, cx)))
            .capture_action(cx.listener(|this, _: &MoveUp, _, cx| this.move_by(-1, cx)))
            .capture_action(cx.listener(|_, _: &Escape, window, cx| window.close_dialog(cx)))
            .capture_action(cx.listener(move |this, _: &Enter, window, cx| {
                if let Some(issue) = rows_enter.get(this.highlighted) {
                    this.start_issue(issue.clone(), window, cx);
                }
            }))
            .child(header)
            .child(search_bar)
            .child(list)
            .child(crate::palette::key_hints(cx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn issue_prompt_formats_context_and_closes_tag() {
        let issue = GitHubIssue {
            number: 42,
            title: "Crash on empty config".into(),
            body: "Steps to reproduce:\n1. Delete config.toml".into(),
            url: "https://github.com/acme/repo/issues/42".into(),
            author: "alex".into(),
            labels: vec!["bug".into(), "high".into()],
            state: "OPEN".into(),
        };
        let p = issue_prompt(&issue);
        assert!(p.contains("issue #42: Crash on empty config"));
        assert!(p.contains("Labels: bug, high"));
        assert!(p.contains("Steps to reproduce:"));
        assert!(p.contains("Closes #42"));
    }
}

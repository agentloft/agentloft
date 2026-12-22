//! How a thread's pull request is shown: a badge by its branch in the title
//! bar, the words and colours the details card uses, and an interactive PR
//! inspection dialog with 1-click "Fix failing checks" and "Address review
//! comments" actions.

use crate::press::ClaimsPress as _;
use crate::spinner::Spinner;
use crate::store::{AppStore, request_in};
use crate::theme::Palette;
use gpui_kit::assets::IconName;
use gpui_kit::component::{Icon, Sizable as _, WindowExt as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, FontWeight, Hsla, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, SharedString, StatefulInteractiveElement as _,
    Styled as _, Window, div, prelude::FluentBuilder as _, px,
};
use loft_protocol::{
    ChecksState, PullRequest, PullRequestCheckDetail, PullRequestDetails, PullRequestReviewComment,
    PullRequestState, Request, Response, ReviewDecision, ThreadId,
};

/// How a pull request stands, in the one colour it gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    /// A check failed.
    Failing,
    /// Checks are queued or running.
    Running,
    /// Every check passed.
    Passing,
    Merged,
    /// Nothing to say in colour: no checks, or closed without merging.
    Quiet,
}

pub fn tone(pr: &PullRequest) -> Tone {
    match pr.state {
        PullRequestState::Merged => Tone::Merged,
        PullRequestState::Closed => Tone::Quiet,
        PullRequestState::Open | PullRequestState::Draft => match pr.checks.rollup() {
            Some(ChecksState::Failing) => Tone::Failing,
            Some(ChecksState::Pending) => Tone::Running,
            Some(ChecksState::Passing) => Tone::Passing,
            None => Tone::Quiet,
        },
    }
}

pub fn color(tone: Tone, p: &Palette) -> Hsla {
    match tone {
        Tone::Failing => p.danger,
        Tone::Running => p.warning,
        Tone::Passing => p.success,
        Tone::Merged => p.info,
        Tone::Quiet => p.muted_foreground,
    }
}

pub fn icon(pr: &PullRequest) -> IconName {
    match pr.state {
        PullRequestState::Merged => IconName::GitMerge,
        _ => IconName::GitPullRequest,
    }
}

pub fn state_label(state: PullRequestState) -> &'static str {
    match state {
        PullRequestState::Open => "Open",
        PullRequestState::Draft => "Draft",
        PullRequestState::Merged => "Merged",
        PullRequestState::Closed => "Closed",
    }
}

pub fn review_label(review: ReviewDecision) -> &'static str {
    match review {
        ReviewDecision::Approved => "Approved",
        ReviewDecision::ChangesRequested => "Changes requested",
        ReviewDecision::ReviewRequired => "Review required",
    }
}

/// "Open · 3 passing, 1 failing, 2 running · Changes requested". Checks
/// and reviews are an open pull request's business: left out once it is
/// merged or closed.
pub fn describe(pr: &PullRequest) -> String {
    let mut parts = vec![state_label(pr.state).to_owned()];
    if pr.is_open() {
        parts.extend(pr.checks.summary());
        parts.extend(pr.review.map(|r| review_label(r).to_owned()));
    }
    parts.join(" · ")
}

/// Compose a targeted prompt asking the agent to fix failing CI checks.
pub fn fix_checks_prompt(pr: &PullRequest, failing: &[PullRequestCheckDetail]) -> String {
    let mut out = format!(
        "Fix the failing CI checks on PR #{} ({}):\n",
        pr.number, pr.url
    );
    for check in failing {
        out.push_str(&format!("\n### Check: {}", check.name));
        if let Some(wf) = &check.workflow {
            out.push_str(&format!(" ({wf})"));
        }
        if let Some(url) = &check.url {
            out.push_str(&format!("\nURL: {url}"));
        }
        if let Some(log) = &check.failed_log {
            out.push_str(&format!("\n```\n{log}\n```"));
        }
        out.push('\n');
    }
    out.push_str("\nInvestigate the failures, fix the root cause, run local verification tests, and report what was fixed.");
    out
}

/// Compose a targeted prompt asking the agent to address unresolved PR review comments.
pub fn address_comments_prompt(pr: &PullRequest, comments: &[PullRequestReviewComment]) -> String {
    let mut out = format!(
        "Address the following unresolved review comments on PR #{} ({}):\n",
        pr.number, pr.url
    );
    for (ix, c) in comments.iter().enumerate() {
        let loc = match (&c.path, c.line) {
            (Some(path), Some(line)) => format!("`{path}:{line}`"),
            (Some(path), None) => format!("`{path}`"),
            _ => "general review".to_owned(),
        };
        out.push_str(&format!(
            "\n{}. {} (by @{}):\n{}\n",
            ix + 1,
            loc,
            c.author,
            c.body
        ));
    }
    out.push_str("\nMake the requested changes carefully, verify tests pass, and summarize how each comment was addressed.");
    out
}

/// The badge by the thread's branch: "#42" in the colour of how it stands.
/// Clicking opens the interactive PR dialog (checks, logs, review comments,
/// 1-click autofix); Cmd/Ctrl-click opens GitHub directly.
pub fn badge(
    pr: &PullRequest,
    thread_id: ThreadId,
    store: Entity<AppStore>,
    p: &Palette,
) -> AnyElement {
    let url = pr.url.clone();
    let pr_snapshot = pr.clone();
    let about = format!(
        "Pull request #{} · {}\nClick to inspect checks & reviews",
        pr.number,
        describe(pr)
    );
    h_flex()
        .id("hdr-pull-request")
        .flex_none()
        .gap_1()
        .items_center()
        .px_2()
        .py(px(3.))
        .rounded(px(7.))
        .text_xs()
        .text_color(color(tone(pr), p))
        .cursor_pointer()
        .hover(|d| d.bg(p.hover))
        .child(Icon::new(icon(pr)).xsmall())
        .child(format!("#{}", pr.number))
        .tooltip(move |window, cx| {
            gpui_kit::component::tooltip::Tooltip::new(about.clone()).build(window, cx)
        })
        .claims_press()
        .on_click(move |ev, window, cx| {
            if ev.modifiers().secondary(cx) {
                crate::file_links::open_outside(&url, cx);
            } else {
                open_dialog(
                    store.clone(),
                    thread_id.clone(),
                    Some(pr_snapshot.clone()),
                    window,
                    cx,
                );
            }
        })
        .into_any_element()
}

/// Open the interactive PR inspection & autofix dialog for `thread_id`.
pub fn open_dialog(
    store: Entity<AppStore>,
    thread_id: ThreadId,
    initial: Option<PullRequest>,
    window: &mut Window,
    cx: &mut App,
) {
    let view = cx.new(|cx| PrDialogView::new(store, thread_id, initial, cx));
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
}

struct PrDialogView {
    store: Entity<AppStore>,
    thread_id: ThreadId,
    initial: Option<PullRequest>,
    details: Option<PullRequestDetails>,
    loading: bool,
    error: Option<String>,
    show_resolved: bool,
}

impl PrDialogView {
    fn new(
        store: Entity<AppStore>,
        thread_id: ThreadId,
        initial: Option<PullRequest>,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut this = Self {
            store,
            thread_id,
            initial,
            details: None,
            loading: false,
            error: None,
            show_resolved: false,
        };
        this.refresh(cx);
        this
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.loading = true;
        self.error = None;
        cx.notify();
        let req = Request::PullRequestDetails {
            thread_id: self.thread_id.clone(),
        };
        request_in(&self.store, req, cx, |this, res, cx| {
            this.loading = false;
            match res {
                Ok(Response::PullRequestDetails { details }) => {
                    this.details = Some(details);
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

    fn dispatch_prompt(&self, prompt: String, window: &mut Window, cx: &mut Context<Self>) {
        let tid = self.thread_id.clone();
        let running = self
            .store
            .read(cx)
            .workspace
            .threads
            .iter()
            .find(|t| t.id == tid)
            .is_some_and(|t| {
                matches!(
                    t.status,
                    loft_protocol::ThreadStatus::Running
                        | loft_protocol::ThreadStatus::WaitingApproval
                )
            });
        self.store.update(cx, |s, cx| {
            if running {
                s.enqueue(tid, crate::store::Outgoing::new(prompt, Vec::new()), cx);
            } else {
                s.send_message(tid, prompt, Vec::new(), cx);
            }
        });
        window.close_dialog(cx);
    }
}

impl Render for PrDialogView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::of(cx);
        let pr = self
            .details
            .as_ref()
            .map(|d| &d.pr)
            .or(self.initial.as_ref());

        let header = h_flex()
            .px_4()
            .py_3()
            .gap_2()
            .items_center()
            .border_b_1()
            .border_color(p.border)
            .child(
                Icon::new(pr.map(icon).unwrap_or(IconName::GitPullRequest))
                    .small()
                    .text_color(pr.map(|x| color(tone(x), &p)).unwrap_or(p.muted_foreground)),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .truncate()
                            .child(match pr {
                                Some(pr) => format!("#{} · {}", pr.number, pr.title),
                                None => "Pull Request".to_owned(),
                            }),
                    )
                    .when_some(pr, |d, pr| {
                        d.child(
                            div()
                                .text_xs()
                                .text_color(p.muted_foreground)
                                .child(describe(pr)),
                        )
                    }),
            )
            .when_some(pr.map(|x| x.url.clone()), |d, url| {
                d.child(
                    h_flex()
                        .id("pr-open-github")
                        .gap_1()
                        .items_center()
                        .px_2()
                        .py_1()
                        .rounded(px(6.))
                        .border_1()
                        .border_color(p.border)
                        .text_xs()
                        .cursor_pointer()
                        .hover(|d| d.bg(p.hover))
                        .child(Icon::new(IconName::ExternalLink).xsmall())
                        .child("GitHub")
                        .on_click(move |_, _, cx| crate::file_links::open_outside(&url, cx)),
                )
            })
            .child(
                div()
                    .id("pr-dialog-refresh")
                    .p_1p5()
                    .rounded(px(6.))
                    .cursor_pointer()
                    .text_color(p.muted_foreground)
                    .hover(|d| d.bg(p.hover).text_color(p.foreground))
                    .child(Icon::new(IconName::RefreshCw).xsmall())
                    .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
            )
            .child(
                div()
                    .id("pr-dialog-close")
                    .p_1p5()
                    .rounded(px(6.))
                    .cursor_pointer()
                    .text_color(p.muted_foreground)
                    .hover(|d| d.bg(p.hover).text_color(p.foreground))
                    .child(Icon::new(IconName::X).xsmall())
                    .on_click(|_, window, cx| window.close_dialog(cx)),
            );

        let body = if self.loading && self.details.is_none() {
            v_flex()
                .h(px(220.))
                .items_center()
                .justify_center()
                .gap_2()
                .child(Spinner::new().color(p.muted_foreground))
                .child(
                    div()
                        .text_xs()
                        .text_color(p.muted_foreground)
                        .child("Fetching CI checks and review comments…"),
                )
                .into_any_element()
        } else if let Some(err) = &self.error {
            v_flex()
                .p_6()
                .gap_2()
                .items_center()
                .child(Icon::new(IconName::CircleAlert).text_color(p.danger))
                .child(div().text_sm().text_color(p.danger).child(err.clone()))
                .into_any_element()
        } else if let Some(details) = &self.details {
            let failing: Vec<PullRequestCheckDetail> = details
                .checks
                .iter()
                .filter(|c| c.state == ChecksState::Failing)
                .cloned()
                .collect();
            let unresolved: Vec<PullRequestReviewComment> = details
                .comments
                .iter()
                .filter(|c| !c.resolved)
                .cloned()
                .collect();
            let resolved_count = details.comments.len().saturating_sub(unresolved.len());
            let pr_copy = details.pr.clone();

            let mut content = v_flex()
                .id("pr-dialog-scroll")
                .max_h(px(460.))
                .overflow_y_scroll()
                .p_4()
                .gap_4();

            // Action bar when there are failing checks or unresolved review comments.
            if !failing.is_empty() || !unresolved.is_empty() {
                let mut bar = h_flex().gap_2().flex_wrap();
                if !failing.is_empty() {
                    let prompt = fix_checks_prompt(&pr_copy, &failing);
                    bar = bar.child(
                        h_flex()
                            .id("pr-fix-ci")
                            .gap_1p5()
                            .items_center()
                            .px_3()
                            .py_1p5()
                            .rounded(px(8.))
                            .bg(p.danger)
                            .text_color(gpui_kit::white())
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .cursor_pointer()
                            .hover(|d| d.opacity(0.9))
                            .child(Icon::new(IconName::Wrench).xsmall())
                            .child(format!(
                                "Fix {} failing check{}",
                                failing.len(),
                                if failing.len() == 1 { "" } else { "s" }
                            ))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.dispatch_prompt(prompt.clone(), window, cx);
                            })),
                    );
                }
                if !unresolved.is_empty() {
                    let prompt = address_comments_prompt(&pr_copy, &unresolved);
                    bar = bar.child(
                        h_flex()
                            .id("pr-address-reviews")
                            .gap_1p5()
                            .items_center()
                            .px_3()
                            .py_1p5()
                            .rounded(px(8.))
                            .bg(p.accent)
                            .text_color(p.accent_foreground)
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .cursor_pointer()
                            .hover(|d| d.opacity(0.9))
                            .child(Icon::new(IconName::MessageSquare).xsmall())
                            .child(format!(
                                "Address {} review comment{}",
                                unresolved.len(),
                                if unresolved.len() == 1 { "" } else { "s" }
                            ))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.dispatch_prompt(prompt.clone(), window, cx);
                            })),
                    );
                }
                content = content.child(bar);
            }

            // Checks section.
            let mut checks_col = v_flex().gap_1p5().child(
                div()
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.muted_foreground)
                    .child(format!("CI CHECKS ({})", details.checks.len())),
            );
            if details.checks.is_empty() {
                checks_col = checks_col.child(
                    div()
                        .text_xs()
                        .text_color(p.faint_foreground)
                        .child("No CI checks reported on this PR."),
                );
            }
            for (ix, check) in details.checks.iter().enumerate() {
                let (icon_name, col) = match check.state {
                    ChecksState::Passing => (IconName::Check, p.success),
                    ChecksState::Failing => (IconName::X, p.danger),
                    ChecksState::Pending => (IconName::Clock, p.warning),
                };
                let url = check.url.clone();
                let mut row = v_flex()
                    .p_2()
                    .rounded(px(8.))
                    .border_1()
                    .border_color(if check.state == ChecksState::Failing {
                        p.danger.opacity(0.35)
                    } else {
                        p.border
                    })
                    .bg(if check.state == ChecksState::Failing {
                        p.danger.opacity(0.06)
                    } else {
                        p.elevated
                    })
                    .gap_1()
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(Icon::new(icon_name).xsmall().text_color(col))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(check.name.clone()),
                            )
                            .when_some(check.workflow.clone(), |d, wf| {
                                d.child(div().text_xs().text_color(p.faint_foreground).child(wf))
                            })
                            .when_some(url, |d, u| {
                                d.child(
                                    div()
                                        .id(SharedString::from(format!("check-link-{ix}")))
                                        .p_1()
                                        .rounded(px(4.))
                                        .cursor_pointer()
                                        .text_color(p.muted_foreground)
                                        .hover(|d| d.bg(p.hover).text_color(p.foreground))
                                        .child(Icon::new(IconName::ExternalLink).xsmall())
                                        .on_click(move |_, _, cx| {
                                            crate::file_links::open_outside(&u, cx)
                                        }),
                                )
                            }),
                    );
                if let Some(log) = &check.failed_log {
                    let preview: String = log
                        .lines()
                        .rev()
                        .take(6)
                        .collect::<Vec<_>>()
                        .into_iter()
                        .rev()
                        .collect::<Vec<_>>()
                        .join("\n");
                    row = row.child(
                        div()
                            .p_2()
                            .rounded(px(6.))
                            .bg(p.background)
                            .text_size(px(11.))
                            .text_color(p.muted_foreground)
                            .child(preview),
                    );
                }
                checks_col = checks_col.child(row);
            }
            content = content.child(checks_col);

            // Review comments section.
            let mut reviews_col = v_flex().gap_1p5().child(
                h_flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.muted_foreground)
                            .child(format!("REVIEW COMMENTS ({} unresolved)", unresolved.len())),
                    )
                    .when(resolved_count > 0, |d| {
                        let show = self.show_resolved;
                        d.child(
                            div()
                                .id("toggle-resolved-comments")
                                .text_xs()
                                .text_color(p.muted_foreground)
                                .cursor_pointer()
                                .hover(|d| d.text_color(p.foreground))
                                .child(if show {
                                    "Hide resolved".to_owned()
                                } else {
                                    format!("Show {resolved_count} resolved")
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.show_resolved = !this.show_resolved;
                                    cx.notify();
                                })),
                        )
                    }),
            );
            let shown_comments: Vec<&PullRequestReviewComment> = details
                .comments
                .iter()
                .filter(|c| self.show_resolved || !c.resolved)
                .collect();
            if shown_comments.is_empty() {
                reviews_col = reviews_col.child(
                    div()
                        .text_xs()
                        .text_color(p.faint_foreground)
                        .child("No unresolved review comments."),
                );
            }
            for (ix, c) in shown_comments.iter().enumerate() {
                let loc = match (&c.path, c.line) {
                    (Some(path), Some(line)) => format!("{path}:{line}"),
                    (Some(path), None) => path.clone(),
                    _ => "General review".to_owned(),
                };
                let one_prompt = address_comments_prompt(&pr_copy, &[(*c).clone()]);
                reviews_col = reviews_col.child(
                    v_flex()
                        .p_2p5()
                        .rounded(px(8.))
                        .border_1()
                        .border_color(p.border)
                        .bg(p.elevated)
                        .gap_1()
                        .when(c.resolved, |d| d.opacity(0.6))
                        .child(
                            h_flex()
                                .gap_2()
                                .items_center()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text_xs()
                                        .font_weight(FontWeight::MEDIUM)
                                        .child(format!("{loc} · @{}", c.author)),
                                )
                                .when(!c.resolved, |d| {
                                    d.child(
                                        div()
                                            .id(SharedString::from(format!("address-one-{ix}")))
                                            .px_2()
                                            .py(px(2.))
                                            .rounded(px(5.))
                                            .bg(p.muted)
                                            .text_xs()
                                            .cursor_pointer()
                                            .hover(|d| d.bg(p.hover))
                                            .child("Address")
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.dispatch_prompt(
                                                    one_prompt.clone(),
                                                    window,
                                                    cx,
                                                );
                                            })),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(p.muted_foreground)
                                .child(c.body.clone()),
                        ),
                );
            }
            content = content.child(reviews_col);
            content.into_any_element()
        } else {
            div().into_any_element()
        };

        v_flex().bg(p.background).child(header).child(body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use loft_protocol::PullRequestChecks;

    fn pr(state: PullRequestState, checks: (u32, u32, u32)) -> PullRequest {
        PullRequest {
            number: 42,
            url: "https://github.com/acme/repo/pull/42".into(),
            title: "Add a changelog".into(),
            state,
            checks: PullRequestChecks {
                passing: checks.0,
                failing: checks.1,
                pending: checks.2,
            },
            review: None,
            head: None,
            refreshed_at_ms: 0,
        }
    }

    #[test]
    fn one_colour_for_how_it_stands() {
        use PullRequestState::*;
        // A failure outweighs what is still running, which outweighs passes.
        assert_eq!(tone(&pr(Open, (3, 1, 2))), Tone::Failing);
        assert_eq!(tone(&pr(Open, (3, 0, 2))), Tone::Running);
        assert_eq!(tone(&pr(Draft, (3, 0, 0))), Tone::Passing);
        assert_eq!(tone(&pr(Open, (0, 0, 0))), Tone::Quiet);
        // Once merged or closed, its checks no longer colour it.
        assert_eq!(tone(&pr(Merged, (3, 1, 2))), Tone::Merged);
        assert_eq!(tone(&pr(Closed, (0, 1, 0))), Tone::Quiet);
    }

    #[test]
    fn described_in_a_line() {
        use PullRequestState::*;
        let mut open = pr(Open, (3, 1, 2));
        assert_eq!(describe(&open), "Open · 3 passing, 1 failing, 2 running");
        open.review = Some(ReviewDecision::ChangesRequested);
        assert_eq!(
            describe(&open),
            "Open · 3 passing, 1 failing, 2 running · Changes requested"
        );
        assert_eq!(describe(&pr(Draft, (0, 0, 0))), "Draft");
        assert_eq!(describe(&pr(Open, (0, 0, 1))), "Open · 1 running");
        let mut merged = pr(Merged, (4, 0, 0));
        merged.review = Some(ReviewDecision::Approved);
        assert_eq!(describe(&merged), "Merged");
    }

    #[test]
    fn prompts_include_logs_and_locations() {
        let p = pr(PullRequestState::Open, (1, 1, 0));
        let failing = vec![PullRequestCheckDetail {
            name: "cargo test".into(),
            state: ChecksState::Failing,
            url: Some("https://github.com/acme/repo/actions/runs/1".into()),
            workflow: Some("CI".into()),
            failed_log: Some("assertion failed: 1 == 2".into()),
        }];
        let ci_prompt = fix_checks_prompt(&p, &failing);
        assert!(ci_prompt.contains("PR #42"));
        assert!(ci_prompt.contains("cargo test"));
        assert!(ci_prompt.contains("assertion failed: 1 == 2"));

        let comments = vec![PullRequestReviewComment {
            id: "1".into(),
            author: "alice".into(),
            path: Some("src/lib.rs".into()),
            line: Some(88),
            body: "Please handle empty input".into(),
            url: None,
            resolved: false,
        }];
        let rev_prompt = address_comments_prompt(&p, &comments);
        assert!(rev_prompt.contains("`src/lib.rs:88`"));
        assert!(rev_prompt.contains("@alice"));
        assert!(rev_prompt.contains("Please handle empty input"));
    }
}

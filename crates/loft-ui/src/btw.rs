//! Ephemeral `/btw` side-chat panel tab: styled to match the main conversation
//! (right-aligned user bubbles, clean unboxed assistant prose, and a floating
//! rounded composer card) while running one-off `Request::AskOnce` questions
//! with compact thread context so it never interrupts or clutters the thread.

use crate::press::ClaimsPress as _;
use crate::spinner::Spinner;
use crate::store::{AppStore, request_in};
use crate::theme::Palette;
use gpui_kit::assets::IconName;
use gpui_kit::component::input::{InputEvent, Textarea, TextareaState};
use gpui_kit::component::text::{TextView, TextViewState};
use gpui_kit::component::{Icon, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    App, AppContext as _, ClipboardItem, Context, Entity, Focusable as _, FontWeight,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, div,
    prelude::FluentBuilder as _, px, relative,
};
use loft_protocol::{HarnessId, ItemBody, Request, Response, ThreadId};

const HARNESS_ORDER: &[&str] = &[
    HarnessId::CLAUDE,
    HarnessId::CODEX,
    HarnessId::ANTIGRAVITY,
    HarnessId::KIRO,
    HarnessId::OPENCODE,
    HarnessId::GEMINI,
];

/// Build a compact context snippet from the thread's most recent messages so
/// `/btw` answers know what the user is working on.
fn thread_context_snippet(store: &AppStore, thread_id: &ThreadId, cx: &App) -> String {
    let Some(state) = store.threads.get(thread_id) else {
        return String::new();
    };
    let Some(model) = state.read(cx).model.as_ref() else {
        return String::new();
    };
    let mut lines = vec![format!(
        "Thread: {} (folder: {})",
        model.thread.title, model.thread.cwd
    )];
    let recent: Vec<String> = model
        .items
        .iter()
        .rev()
        .filter_map(|item| match &item.body {
            ItemBody::UserMessage { text, .. } => {
                let s: String = text.trim().chars().take(300).collect();
                (!s.is_empty()).then(|| format!("User: {s}"))
            }
            ItemBody::AssistantMessage { text } => {
                let s: String = text.trim().chars().take(400).collect();
                (!s.is_empty()).then(|| format!("Assistant: {s}"))
            }
            _ => None,
        })
        .take(4)
        .collect();
    for msg in recent.into_iter().rev() {
        lines.push(msg);
    }
    lines.join("\n")
}

struct Exchange {
    question: String,
    answer: Option<String>,
    rendered: Option<Entity<TextViewState>>,
    error: Option<String>,
}

pub struct BtwView {
    store: Entity<AppStore>,
    thread_id: ThreadId,
    /// Optional agent override for side-chat (`None` = use the thread's agent).
    harness_override: Option<HarnessId>,
    input: Entity<TextareaState>,
    history: Vec<Exchange>,
    asking: bool,
    _sub: Subscription,
}

impl BtwView {
    pub fn new(
        store: Entity<AppStore>,
        thread_id: ThreadId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(1, 6)
                .submit_on_enter(true)
                .placeholder("Ask a quick side question…")
        });
        let sub = cx.subscribe_in(&input, window, |this, _, event, window, cx| match event {
            InputEvent::PressEnter { shift: false, .. } => {
                this.submit(window, cx);
            }
            InputEvent::Change => {
                cx.notify();
            }
            _ => {}
        });
        Self {
            store,
            thread_id,
            harness_override: None,
            input,
            history: Vec::new(),
            asking: false,
            _sub: sub,
        }
    }

    pub fn focus_input(&self, window: &mut Window, cx: &mut App) {
        let focus = self.input.read(cx).focus_handle(cx);
        window.focus(&focus, cx);
    }

    pub fn ask_question(&mut self, question: String, window: &mut Window, cx: &mut Context<Self>) {
        let q = question.trim().to_owned();
        if !q.is_empty() && !self.asking {
            self.ask(q, cx);
        }
        self.focus_input(window, cx);
    }

    fn effective_harness(&self, cx: &App) -> (HarnessId, Option<String>) {
        let store = self.store.read(cx);
        if let Some(h) = &self.harness_override {
            return (h.clone(), None);
        }
        if let Some(t) = store.workspace.thread(&self.thread_id) {
            return (t.harness.clone(), t.model.clone());
        }
        (store.default_harness.clone(), None)
    }

    fn cycle_harness(&mut self, cx: &mut Context<Self>) {
        let store = self.store.read(cx);
        let available: Vec<HarnessId> = HARNESS_ORDER
            .iter()
            .filter(|&&id| {
                let h = HarnessId(id.to_owned());
                !store.disabled_agents.contains(id)
                    && store.harness_status.get(&h).is_none_or(|st| st.installed)
            })
            .map(|&id| HarnessId(id.to_owned()))
            .collect();
        if available.is_empty() {
            return;
        }
        let current = self.effective_harness(cx).0;
        let next = available
            .iter()
            .position(|h| h == &current)
            .map(|i| available[(i + 1) % available.len()].clone())
            .unwrap_or_else(|| available[0].clone());
        self.harness_override = Some(next);
        cx.notify();
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.asking {
            return;
        }
        let q = self.input.read(cx).value().trim().to_owned();
        if q.is_empty() {
            return;
        }
        self.input.update(cx, |s, cx| s.set_value("", window, cx));
        self.ask(q, cx);
    }

    fn ask(&mut self, question: String, cx: &mut Context<Self>) {
        let (harness, model) = self.effective_harness(cx);
        let context = thread_context_snippet(self.store.read(cx), &self.thread_id, cx);

        let mut prompt = String::from(
            "Answer the user's quick side question concisely and directly. You have no tools in this side-chat; rely on the provided context and general knowledge.\n",
        );
        if !context.is_empty() {
            prompt.push_str("\nActive thread context:\n");
            prompt.push_str(&context);
            prompt.push('\n');
        }
        if !self.history.is_empty() {
            prompt.push_str("\nPrevious side-chat turns:\n");
            for ex in self.history.iter().rev().take(3).rev() {
                prompt.push_str(&format!("Q: {}\n", ex.question));
                if let Some(a) = &ex.answer {
                    let short: String = a.chars().take(500).collect();
                    prompt.push_str(&format!("A: {short}\n"));
                }
            }
        }
        prompt.push_str(&format!("\nQuestion: {question}"));

        let ix = self.history.len();
        self.history.push(Exchange {
            question,
            answer: None,
            rendered: None,
            error: None,
        });
        self.asking = true;
        cx.notify();

        let req = Request::AskOnce {
            prompt,
            harness: Some(harness),
            model,
        };
        request_in(&self.store, req, cx, move |this, res, cx| {
            this.asking = false;
            if let Some(ex) = this.history.get_mut(ix) {
                match res {
                    Ok(Response::Text { text }) => {
                        let view = cx.new(|cx| {
                            TextViewState::markdown(&text, cx)
                                .selectable(true)
                                .scrollable(false)
                        });
                        ex.answer = Some(text);
                        ex.rendered = Some(view);
                    }
                    Ok(other) => {
                        ex.error = Some(format!("unexpected response: {other:?}"));
                    }
                    Err(err) => {
                        ex.error = Some(err.message);
                    }
                }
            }
            cx.notify();
        });
    }
}

impl Render for BtwView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::of(cx);
        let (harness, _) = self.effective_harness(cx);
        let agent_label = crate::workspace::harness_name(&harness);
        let has_history = !self.history.is_empty();
        let has_text = !self.input.read(cx).value().trim().is_empty();
        let can_send = has_text && !self.asking;

        let mut timeline = v_flex()
            .id("btw-scroll")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .px_5()
            .pt_5()
            .pb_4()
            .gap_5();

        if self.history.is_empty() {
            timeline = timeline.child(
                v_flex()
                    .flex_1()
                    .py_12()
                    .px_4()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .child(crate::brand::agent_logo(harness.as_str(), px(26.), &p))
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.foreground)
                            .child(format!("Side-chat with {agent_label}")),
                    )
                    .child(div().text_xs().text_color(p.muted_foreground).child(
                        "Ephemeral Q&A beside your thread — won't interrupt or pollute history.",
                    )),
            );
        } else {
            for (ix, ex) in self.history.iter().enumerate() {
                // 1. Right-aligned user bubble (matches main chat items.rs).
                timeline = timeline.child(
                    v_flex().w_full().items_end().child(
                        div()
                            .max_w(relative(0.84))
                            .px_4()
                            .py(px(9.))
                            .rounded(px(18.))
                            .bg(p.bubble)
                            .text_sm()
                            .text_color(p.foreground)
                            .child(ex.question.clone()),
                    ),
                );

                // 2. Unboxed assistant reply (or thinking / error state).
                if let Some(err) = &ex.error {
                    let retry_q = ex.question.clone();
                    timeline = timeline.child(
                        v_flex()
                            .gap_2()
                            .px_3()
                            .py_2p5()
                            .rounded(px(10.))
                            .border_1()
                            .border_color(p.danger.opacity(0.35))
                            .bg(p.danger.opacity(0.06))
                            .child(div().text_xs().text_color(p.danger).child(err.clone()))
                            .child(
                                h_flex().child(
                                    div()
                                        .id(SharedString::from(format!("btw-retry-{ix}")))
                                        .px_2()
                                        .py(px(2.))
                                        .rounded(px(6.))
                                        .border_1()
                                        .border_color(p.border)
                                        .text_xs()
                                        .text_color(p.foreground)
                                        .cursor_pointer()
                                        .hover(|d| d.bg(p.hover))
                                        .child("Retry")
                                        .claims_press()
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            if !this.asking {
                                                this.ask(retry_q.clone(), cx);
                                            }
                                        })),
                                ),
                            ),
                    );
                } else if let Some(view) = &ex.rendered {
                    let copy_text = ex.answer.clone().unwrap_or_default();
                    timeline = timeline.child(
                        v_flex()
                            .gap_2()
                            .child(
                                div().text_sm().text_color(p.foreground).child(
                                    TextView::new(view)
                                        .selectable(true)
                                        .scrollable(false)
                                        .on_link_click(|url, _, _, cx| {
                                            crate::file_links::open_outside(url, cx)
                                        }),
                                ),
                            )
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .text_xs()
                                    .text_color(p.faint_foreground)
                                    .child(Icon::new(IconName::Check).xsmall())
                                    .child("Done")
                                    .child(
                                        div()
                                            .id(SharedString::from(format!("btw-copy-{ix}")))
                                            .p_1()
                                            .rounded(px(5.))
                                            .cursor_pointer()
                                            .text_color(p.muted_foreground)
                                            .hover(|d| d.bg(p.hover).text_color(p.foreground))
                                            .child(Icon::new(IconName::Copy).xsmall())
                                            .tooltip(|window, cx| {
                                                gpui_kit::component::tooltip::Tooltip::new(
                                                    "Copy reply",
                                                )
                                                .build(window, cx)
                                            })
                                            .on_click(move |_, _, cx| {
                                                cx.write_to_clipboard(ClipboardItem::new_string(
                                                    copy_text.clone(),
                                                ));
                                            }),
                                    ),
                            ),
                    );
                } else {
                    timeline = timeline.child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .text_xs()
                            .text_color(p.muted_foreground)
                            .child(Spinner::new().xsmall().color(p.accent))
                            .child("Thinking…"),
                    );
                }
            }
        }

        // Main-chat-style floating rounded composer card.
        let send_btn = div()
            .id("btw-send")
            .size(px(30.))
            .rounded_full()
            .flex()
            .items_center()
            .justify_center()
            .when(can_send, |d| {
                d.bg(p.accent)
                    .text_color(p.accent_foreground)
                    .cursor_pointer()
                    .hover(|d| d.opacity(0.9))
            })
            .when(!can_send, |d| d.bg(p.muted).text_color(p.faint_foreground))
            .child(if self.asking {
                Spinner::new()
                    .xsmall()
                    .color(p.muted_foreground)
                    .into_any_element()
            } else {
                Icon::new(IconName::ArrowUp).small().into_any_element()
            })
            .claims_press()
            .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx)));

        let composer = div().flex_shrink_0().px_4().pb_4().pt_1().child(
            v_flex()
                .id("btw-composer-card")
                .p_2()
                .gap_2()
                .rounded(px(18.))
                .border_1()
                .border_color(p.border)
                .bg(p.elevated)
                .shadow_lg()
                .child(
                    div()
                        .px_2()
                        .pt_1()
                        .child(Textarea::new(&self.input).appearance(false)),
                )
                .child(
                    h_flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .px_1()
                        .child(
                            h_flex()
                                .gap_1p5()
                                .items_center()
                                .child(
                                    h_flex()
                                        .id("btw-cycle-agent")
                                        .gap_1p5()
                                        .items_center()
                                        .px_2()
                                        .py_1()
                                        .rounded(px(8.))
                                        .text_xs()
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(p.foreground)
                                        .cursor_pointer()
                                        .hover(|d| d.bg(p.hover))
                                        .child(crate::brand::agent_logo(
                                            harness.as_str(),
                                            px(14.),
                                            &p,
                                        ))
                                        .child(agent_label)
                                        .tooltip(|window, cx| {
                                            gpui_kit::component::tooltip::Tooltip::new(
                                                "Click to switch which agent answers /btw",
                                            )
                                            .build(window, cx)
                                        })
                                        .claims_press()
                                        .on_click(
                                            cx.listener(|this, _, _, cx| this.cycle_harness(cx)),
                                        ),
                                )
                                .when(has_history, |d| {
                                    d.child(
                                        div()
                                            .id("btw-clear")
                                            .px_2()
                                            .py_1()
                                            .rounded(px(8.))
                                            .text_xs()
                                            .text_color(p.muted_foreground)
                                            .cursor_pointer()
                                            .hover(|d| d.bg(p.hover).text_color(p.foreground))
                                            .child("Clear")
                                            .claims_press()
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.history.clear();
                                                cx.notify();
                                            })),
                                    )
                                }),
                        )
                        .child(send_btn),
                ),
        );

        v_flex()
            .size_full()
            .bg(p.background)
            .child(timeline)
            .child(composer)
    }
}

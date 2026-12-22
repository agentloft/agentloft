//! Reusable Prompt Library: browse, insert, create, edit, and delete saved
//! Markdown prompt templates stored in `<project>/.agentloft/prompts/*.md`
//! (Project scope) or `<home>/prompts/*.md` (User scope).

use crate::press::ClaimsPress as _;
use crate::spinner::Spinner;
use crate::store::{AppStore, request_in};
use crate::theme::Palette;
use gpui_kit::assets::IconName;
use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::component::{Icon, Sizable as _, WindowExt as _, h_flex, v_flex};
use gpui_kit::{
    App, AppContext as _, Context, Entity, Focusable as _, FontWeight, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, ScrollHandle, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, div,
    prelude::FluentBuilder as _, px,
};
use loft_protocol::{ProjectId, PromptScope, PromptTemplate, Request, Response};
use std::rc::Rc;

type OnInsert = Rc<dyn Fn(String, &mut Window, &mut App)>;

/// Open the Prompt Library dialog. Picking a prompt invokes `on_insert`.
/// When `initial_draft` is `Some`, opens straight into the "New prompt" editor
/// pre-filled with that text.
pub fn open(
    store: Entity<AppStore>,
    project_id: Option<ProjectId>,
    initial_draft: Option<String>,
    on_insert: impl Fn(String, &mut Window, &mut App) + 'static,
    window: &mut Window,
    cx: &mut App,
) {
    let on_insert: OnInsert = Rc::new(on_insert);
    let view = cx
        .new(|cx| PromptLibraryView::new(store, project_id, initial_draft, on_insert, window, cx));
    let focus = view.read(cx).initial_focus(cx);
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

struct Editor {
    /// Original id when editing an existing prompt, empty for a new one.
    id: String,
    scope: PromptScope,
    name: Entity<InputState>,
    description: Entity<InputState>,
    body: Entity<TextareaState>,
    saving: bool,
    error: Option<String>,
}

struct PromptLibraryView {
    store: Entity<AppStore>,
    project_id: Option<ProjectId>,
    on_insert: OnInsert,
    search: Entity<InputState>,
    query: String,
    prompts: Vec<PromptTemplate>,
    loading: bool,
    error: Option<String>,
    highlighted: usize,
    scroll: ScrollHandle,
    editor: Option<Editor>,
    _subs: Vec<Subscription>,
}

impl PromptLibraryView {
    fn new(
        store: Entity<AppStore>,
        project_id: Option<ProjectId>,
        initial_draft: Option<String>,
        on_insert: OnInsert,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search saved prompts…"));
        let sub = cx.subscribe_in(&search, window, |this, state, event, _, cx| {
            if matches!(event, InputEvent::Change) {
                this.query = state.read(cx).value().to_lowercase();
                this.highlighted = 0;
                cx.notify();
            }
        });
        let mut this = Self {
            store,
            project_id,
            on_insert,
            search,
            query: String::new(),
            prompts: Vec::new(),
            loading: false,
            error: None,
            highlighted: 0,
            scroll: ScrollHandle::new(),
            editor: None,
            _subs: vec![sub],
        };
        if let Some(draft) = initial_draft {
            this.open_editor(None, Some(draft), window, cx);
        }
        this.fetch(cx);
        this
    }

    fn initial_focus(&self, cx: &App) -> gpui_kit::FocusHandle {
        if let Some(ed) = &self.editor {
            ed.name.read(cx).focus_handle(cx)
        } else {
            self.search.read(cx).focus_handle(cx)
        }
    }

    fn fetch(&mut self, cx: &mut Context<Self>) {
        self.loading = true;
        self.error = None;
        cx.notify();
        let req = Request::ListPrompts {
            project_id: self.project_id.clone(),
        };
        request_in(&self.store, req, cx, |this, res, cx| {
            this.loading = false;
            match res {
                Ok(Response::Prompts { prompts }) => {
                    let project_id = this.project_id.clone();
                    this.prompts = prompts.clone();
                    this.store
                        .update(cx, |s, cx| s.set_prompts(project_id, prompts, cx));
                }
                Ok(other) => this.error = Some(format!("unexpected response: {other:?}")),
                Err(err) => this.error = Some(err.message),
            }
            cx.notify();
        });
    }

    fn open_editor(
        &mut self,
        existing: Option<&PromptTemplate>,
        draft_body: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let name = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder("e.g. Deep Code Review");
            if let Some(p) = existing {
                s.set_value(p.name.clone(), window, cx);
            }
            s
        });
        let description = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder("Short description (optional)");
            if let Some(p) = existing {
                s.set_value(p.description.clone(), window, cx);
            }
            s
        });
        let body = cx.new(|cx| {
            let mut s = TextareaState::new(window, cx)
                .placeholder("Prompt instructions to insert into the composer…")
                .auto_grow(5, 14);
            if let Some(p) = existing {
                s.set_value(p.body.clone(), window, cx);
            } else if let Some(b) = draft_body {
                s.set_value(b, window, cx);
            }
            s
        });
        let scope = existing.map(|p| p.scope).unwrap_or_else(|| {
            if self.project_id.is_some() {
                PromptScope::Project
            } else {
                PromptScope::User
            }
        });
        let focus = name.read(cx).focus_handle(cx);
        self.editor = Some(Editor {
            id: existing.map(|p| p.id.clone()).unwrap_or_default(),
            scope,
            name,
            description,
            body,
            saving: false,
            error: None,
        });
        window.focus(&focus, cx);
        cx.notify();
    }

    fn save_editor(&mut self, cx: &mut Context<Self>) {
        let Some(ed) = self.editor.as_mut() else {
            return;
        };
        let name = ed.name.read(cx).value().trim().to_owned();
        let description = ed.description.read(cx).value().trim().to_owned();
        let body = ed.body.read(cx).value().trim().to_owned();
        if name.is_empty() {
            ed.error = Some("Please enter a prompt name.".into());
            cx.notify();
            return;
        }
        if body.is_empty() {
            ed.error = Some("Prompt body cannot be empty.".into());
            cx.notify();
            return;
        }
        ed.saving = true;
        ed.error = None;
        let req = Request::SavePrompt {
            project_id: self.project_id.clone(),
            scope: ed.scope,
            id: ed.id.clone(),
            name,
            description,
            body,
        };
        cx.notify();
        request_in(&self.store, req, cx, |this, res, cx| match res {
            Ok(Response::Prompts { prompts }) => {
                let project_id = this.project_id.clone();
                this.prompts = prompts.clone();
                this.editor = None;
                this.store
                    .update(cx, |s, cx| s.set_prompts(project_id, prompts, cx));
                cx.notify();
            }
            Ok(other) => {
                if let Some(ed) = this.editor.as_mut() {
                    ed.saving = false;
                    ed.error = Some(format!("unexpected response: {other:?}"));
                }
                cx.notify();
            }
            Err(err) => {
                if let Some(ed) = this.editor.as_mut() {
                    ed.saving = false;
                    ed.error = Some(err.message);
                }
                cx.notify();
            }
        });
    }

    fn delete_prompt(&mut self, scope: PromptScope, id: String, cx: &mut Context<Self>) {
        let req = Request::DeletePrompt {
            project_id: self.project_id.clone(),
            scope,
            id,
        };
        request_in(&self.store, req, cx, |this, res, cx| {
            if let Ok(Response::Prompts { prompts }) = res {
                let project_id = this.project_id.clone();
                this.prompts = prompts.clone();
                this.store
                    .update(cx, |s, cx| s.set_prompts(project_id, prompts, cx));
                cx.notify();
            }
        });
    }

    fn filtered(&self) -> Vec<PromptTemplate> {
        if self.query.is_empty() {
            return self.prompts.clone();
        }
        let q = &self.query;
        self.prompts
            .iter()
            .filter(|p| {
                p.name.to_lowercase().contains(q)
                    || p.description.to_lowercase().contains(q)
                    || p.body.to_lowercase().contains(q)
            })
            .cloned()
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

    fn insert(&self, prompt: &PromptTemplate, window: &mut Window, cx: &mut Context<Self>) {
        let body = prompt.body.clone();
        let on_insert = self.on_insert.clone();
        window.close_dialog(cx);
        on_insert(body, window, cx);
    }
}

impl Render for PromptLibraryView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        use gpui_kit::component::input::{Enter, Escape, MoveDown, MoveUp};
        let p = Palette::of(cx);

        if let Some(ed) = &self.editor {
            let can_project = self.project_id.is_some();
            let scope = ed.scope;
            let saving = ed.saving;
            let err = ed.error.clone();
            let title = if ed.id.is_empty() {
                "New Prompt"
            } else {
                "Edit Prompt"
            };
            let name_input = ed.name.clone();
            let desc_input = ed.description.clone();
            let body_input = ed.body.clone();

            return v_flex()
                .bg(p.background)
                .child(
                    h_flex()
                        .px_4()
                        .py_3()
                        .gap_2()
                        .items_center()
                        .border_b_1()
                        .border_color(p.border)
                        .child(
                            div()
                                .id("prompt-ed-back")
                                .p_1()
                                .rounded(px(6.))
                                .cursor_pointer()
                                .text_color(p.muted_foreground)
                                .hover(|d| d.bg(p.hover).text_color(p.foreground))
                                .child(Icon::new(IconName::ArrowLeft).small())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.editor = None;
                                    cx.notify();
                                })),
                        )
                        .child(
                            div()
                                .flex_1()
                                .text_sm()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(title),
                        )
                        .child(
                            div()
                                .id("prompt-ed-close")
                                .p_1p5()
                                .rounded(px(6.))
                                .cursor_pointer()
                                .text_color(p.muted_foreground)
                                .hover(|d| d.bg(p.hover).text_color(p.foreground))
                                .child(Icon::new(IconName::X).xsmall())
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        ),
                )
                .child(
                    v_flex()
                        .p_4()
                        .gap_3()
                        .child(
                            v_flex()
                                .gap_1()
                                .child(div().text_xs().text_color(p.muted_foreground).child("Name"))
                                .child(Input::new(&name_input)),
                        )
                        .child(
                            v_flex()
                                .gap_1()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(p.muted_foreground)
                                        .child("Description"),
                                )
                                .child(Input::new(&desc_input)),
                        )
                        .when(can_project, |d| {
                            d.child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(p.muted_foreground)
                                            .child("Save in:"),
                                    )
                                    .child(
                                        div()
                                            .id("scope-project")
                                            .px_2p5()
                                            .py_1()
                                            .rounded(px(6.))
                                            .text_xs()
                                            .cursor_pointer()
                                            .when(scope == PromptScope::Project, |d| {
                                                d.bg(p.selected)
                                                    .text_color(p.foreground)
                                                    .font_weight(FontWeight::MEDIUM)
                                            })
                                            .when(scope != PromptScope::Project, |d| {
                                                d.text_color(p.muted_foreground)
                                                    .hover(|d| d.bg(p.hover))
                                            })
                                            .child("Project (.agentloft/prompts)")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                if let Some(ed) = this.editor.as_mut() {
                                                    ed.scope = PromptScope::Project;
                                                    cx.notify();
                                                }
                                            })),
                                    )
                                    .child(
                                        div()
                                            .id("scope-user")
                                            .px_2p5()
                                            .py_1()
                                            .rounded(px(6.))
                                            .text_xs()
                                            .cursor_pointer()
                                            .when(scope == PromptScope::User, |d| {
                                                d.bg(p.selected)
                                                    .text_color(p.foreground)
                                                    .font_weight(FontWeight::MEDIUM)
                                            })
                                            .when(scope != PromptScope::User, |d| {
                                                d.text_color(p.muted_foreground)
                                                    .hover(|d| d.bg(p.hover))
                                            })
                                            .child("Global (all projects)")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                if let Some(ed) = this.editor.as_mut() {
                                                    ed.scope = PromptScope::User;
                                                    cx.notify();
                                                }
                                            })),
                                    ),
                            )
                        })
                        .child(
                            v_flex()
                                .gap_1()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(p.muted_foreground)
                                        .child("Prompt"),
                                )
                                .child(Textarea::new(&body_input)),
                        )
                        .when_some(err, |d, e| {
                            d.child(div().text_xs().text_color(p.danger).child(e))
                        })
                        .child(
                            h_flex()
                                .justify_end()
                                .gap_2()
                                .child(
                                    div()
                                        .id("prompt-ed-cancel")
                                        .px_3()
                                        .py_1p5()
                                        .rounded(px(7.))
                                        .text_xs()
                                        .text_color(p.muted_foreground)
                                        .cursor_pointer()
                                        .hover(|d| d.bg(p.hover).text_color(p.foreground))
                                        .child("Cancel")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.editor = None;
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    div()
                                        .id("prompt-ed-save")
                                        .px_3()
                                        .py_1p5()
                                        .rounded(px(7.))
                                        .bg(p.accent)
                                        .text_color(p.accent_foreground)
                                        .text_xs()
                                        .font_weight(FontWeight::MEDIUM)
                                        .cursor_pointer()
                                        .hover(|d| d.opacity(0.9))
                                        .child(if saving { "Saving…" } else { "Save prompt" })
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            if this.editor.as_ref().is_some_and(|e| !e.saving) {
                                                this.save_editor(cx);
                                            }
                                        })),
                                ),
                        ),
                )
                .into_any_element();
        }

        let rows = self.filtered();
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
            .child(Icon::new(IconName::BookOpen).small().text_color(p.accent))
            .child(
                div()
                    .flex_1()
                    .text_sm()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("Prompt Library"),
            )
            .child(
                h_flex()
                    .id("prompt-new-btn")
                    .gap_1()
                    .items_center()
                    .px_2p5()
                    .py_1()
                    .rounded(px(7.))
                    .bg(p.accent)
                    .text_color(p.accent_foreground)
                    .text_xs()
                    .font_weight(FontWeight::MEDIUM)
                    .cursor_pointer()
                    .hover(|d| d.opacity(0.9))
                    .child(Icon::new(IconName::Plus).xsmall())
                    .child("New prompt")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.open_editor(None, None, window, cx);
                    })),
            )
            .child(
                div()
                    .id("prompt-lib-close")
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
            .id("prompt-lib-list")
            .max_h(px(360.))
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .p_2()
            .gap_1();

        if self.loading && self.prompts.is_empty() {
            list = list.child(
                v_flex()
                    .h(px(160.))
                    .items_center()
                    .justify_center()
                    .child(Spinner::new().color(p.muted_foreground)),
            );
        } else if let Some(err) = &self.error {
            list = list.child(
                div()
                    .p_4()
                    .text_xs()
                    .text_color(p.danger)
                    .child(err.clone()),
            );
        } else if rows.is_empty() {
            list = list.child(
                v_flex()
                    .p_6()
                    .items_center()
                    .gap_1()
                    .child(div().text_sm().text_color(p.muted_foreground).child(
                        if self.query.is_empty() {
                            "No saved prompts yet."
                        } else {
                            "No prompts match your search."
                        },
                    ))
                    .child(div().text_xs().text_color(p.faint_foreground).child(
                        "Save prompts in .agentloft/prompts/ or globally to reuse across threads.",
                    )),
            );
        } else {
            for (ix, prompt) in rows.iter().enumerate() {
                let active = ix == self.highlighted;
                let picked = prompt.clone();
                let edit_p = prompt.clone();
                let del_scope = prompt.scope;
                let del_id = prompt.id.clone();
                let scope_label = match prompt.scope {
                    PromptScope::Project => "Project",
                    PromptScope::User => "Global",
                };
                let subtitle = if !prompt.description.is_empty() {
                    prompt.description.clone()
                } else {
                    prompt
                        .body
                        .lines()
                        .next()
                        .unwrap_or("")
                        .chars()
                        .take(90)
                        .collect()
                };
                list = list.child(
                    h_flex()
                        .id(SharedString::from(format!("prompt-row-{ix}")))
                        .px_3()
                        .py_2()
                        .gap_2()
                        .items_center()
                        .rounded(px(8.))
                        .cursor_pointer()
                        .when(active, |d| d.bg(p.selected))
                        .when(!active, |d| d.hover(|d| d.bg(p.hover)))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.insert(&picked, window, cx);
                        }))
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap(px(2.))
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .items_center()
                                        .child(
                                            div()
                                                .text_sm()
                                                .font_weight(FontWeight::MEDIUM)
                                                .truncate()
                                                .child(prompt.name.clone()),
                                        )
                                        .child(
                                            div()
                                                .flex_none()
                                                .px_1p5()
                                                .py(px(1.))
                                                .rounded(px(5.))
                                                .bg(p.muted)
                                                .text_size(px(11.))
                                                .text_color(p.muted_foreground)
                                                .child(scope_label),
                                        ),
                                )
                                .when(!subtitle.is_empty(), |d| {
                                    d.child(
                                        div()
                                            .text_xs()
                                            .text_color(p.muted_foreground)
                                            .truncate()
                                            .child(subtitle),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .id(SharedString::from(format!("prompt-edit-{ix}")))
                                .p_1()
                                .rounded(px(5.))
                                .text_color(p.muted_foreground)
                                .hover(|d| d.bg(p.hover).text_color(p.foreground))
                                .child(Icon::new(IconName::Pencil).xsmall())
                                .claims_press()
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.open_editor(Some(&edit_p), None, window, cx);
                                })),
                        )
                        .child(
                            div()
                                .id(SharedString::from(format!("prompt-del-{ix}")))
                                .p_1()
                                .rounded(px(5.))
                                .text_color(p.muted_foreground)
                                .hover(|d| d.bg(p.hover).text_color(p.danger))
                                .child(Icon::new(IconName::Trash).xsmall())
                                .claims_press()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.delete_prompt(del_scope, del_id.clone(), cx);
                                })),
                        ),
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
                if let Some(prompt) = rows_enter.get(this.highlighted) {
                    this.insert(prompt, window, cx);
                }
            }))
            .child(header)
            .child(search_bar)
            .child(list)
            .child(crate::palette::key_hints(cx))
            .into_any_element()
    }
}

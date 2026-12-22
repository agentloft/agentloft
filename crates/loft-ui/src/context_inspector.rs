//! Workspace Context Inspector: browse project & global Rules (`AGENTS.md`,
//! `CLAUDE.md`, `GEMINI.md`, `.agentloft/config.toml`), `SKILL.md` skills, and
//! configured MCP servers (with env secret values redacted). Click any file to
//! open and edit it inline in Agentloft's File Viewer, or create a missing
//! rule/config file with one click.

use crate::press::ClaimsPress as _;
use crate::spinner::Spinner;
use crate::store::{AppStore, request_in};
use crate::theme::Palette;
use gpui_kit::assets::IconName;
use gpui_kit::component::{Icon, Sizable as _, WindowExt as _, h_flex, v_flex};
use gpui_kit::{
    App, AppContext as _, Context, Entity, FontWeight, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, SharedString, StatefulInteractiveElement as _, Styled as _, Window,
    div, prelude::FluentBuilder as _, px,
};
use loft_protocol::{
    ContextFile, FsRoot, ProjectId, PromptScope, Request, Response, ThreadId, WorkspaceContext,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Section {
    Rules,
    Skills,
    Mcp,
}

/// Open the Rules, Skills & MCP Inspector dialog.
pub fn open(
    store: Entity<AppStore>,
    project_id: Option<ProjectId>,
    project_name: Option<String>,
    thread_id: Option<ThreadId>,
    window: &mut Window,
    cx: &mut App,
) {
    let view =
        cx.new(|cx| ContextInspectorView::new(store, project_id, project_name, thread_id, cx));
    window.open_dialog(cx, move |dialog, window, _| {
        let narrow = crate::theme::is_narrow(window);
        dialog
            .w(crate::theme::dialog_width(window, 660.))
            .p_0()
            .overflow_hidden()
            .margin_top(px(if narrow { 24. } else { 72. }))
            .close_button(false)
            .child(view.clone())
    });
}

struct ContextInspectorView {
    store: Entity<AppStore>,
    project_id: Option<ProjectId>,
    project_name: Option<String>,
    thread_id: Option<ThreadId>,
    section: Section,
    context: Option<WorkspaceContext>,
    loading: bool,
    error: Option<String>,
}

impl ContextInspectorView {
    fn new(
        store: Entity<AppStore>,
        project_id: Option<ProjectId>,
        project_name: Option<String>,
        thread_id: Option<ThreadId>,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut this = Self {
            store,
            project_id,
            project_name,
            thread_id,
            section: Section::Rules,
            context: None,
            loading: false,
            error: None,
        };
        this.refresh(cx);
        this
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.loading = true;
        self.error = None;
        cx.notify();
        let req = Request::InspectWorkspaceContext {
            project_id: self.project_id.clone(),
        };
        request_in(&self.store, req, cx, |this, res, cx| {
            this.loading = false;
            match res {
                Ok(Response::WorkspaceContext { context }) => {
                    this.context = Some(context);
                }
                Ok(other) => this.error = Some(format!("unexpected response: {other:?}")),
                Err(err) => this.error = Some(err.message),
            }
            cx.notify();
        });
    }

    fn open_file(&self, file: &ContextFile, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tid) = self.thread_id.clone() else {
            return;
        };
        let target = if file.scope == PromptScope::Project {
            file.rel_path.clone()
        } else {
            file.abs_path.clone()
        };
        self.store.update(cx, |s, cx| s.open_file(tid, target, cx));
        window.close_dialog(cx);
    }

    fn create_and_open(&mut self, file: &ContextFile, window: &mut Window, cx: &mut Context<Self>) {
        let Some(pid) = self.project_id.clone() else {
            return;
        };
        let template = default_template(&file.rel_path);
        let rel_path = file.rel_path.clone();
        let tid = self.thread_id.clone();
        let req = Request::WriteFile {
            root: FsRoot::Project(pid),
            rel_path: rel_path.clone(),
            content: template,
        };
        let store = self.store.clone();
        window.close_dialog(cx);
        if let Some(client) = store.read(cx).client() {
            cx.spawn(async move |_, cx| {
                if let Ok(Response::Ok) = client.request(req).await
                    && let Some(tid) = tid
                {
                    store.update(cx, |s, cx| s.open_file(tid, rel_path, cx));
                }
            })
            .detach();
        }
    }
}

fn default_template(rel_path: &str) -> String {
    match rel_path {
        ".agentloft/config.toml" => {
            "# Worktree setup & project actions for Agentloft\n\n[[actions]]\nname = \"Test\"\ncommand = \"\"\n"
                .to_owned()
        }
        ".mcp.json" => "{\n  \"mcpServers\": {}\n}\n".to_owned(),
        _ => format!("# {rel_path}\n\nProject instructions and conventions for coding agents.\n"),
    }
}

impl Render for ContextInspectorView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        use gpui_kit::component::input::Escape;
        let p = Palette::of(cx);
        let ctx = self.context.as_ref();
        let rules_n = ctx.map_or(0, |c| c.rules.iter().filter(|r| r.exists).count());
        let skills_n = ctx.map_or(0, |c| c.skills.len());
        let mcp_n = ctx.map_or(0, |c| c.mcp_servers.len());

        let tabs_spec = [
            (Section::Rules, format!("Rules & Config ({rules_n})")),
            (Section::Skills, format!("Skills ({skills_n})")),
            (Section::Mcp, format!("MCP Servers ({mcp_n})")),
        ];
        let mut tabs = h_flex().p(px(2.)).gap(px(2.)).rounded(px(8.)).bg(p.muted);
        for (sec, label) in tabs_spec {
            let active = self.section == sec;
            tabs = tabs.child(
                div()
                    .id(SharedString::from(format!("ctx-tab-{label}")))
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
                        this.section = sec;
                        cx.notify();
                    })),
            );
        }

        let title = match &self.project_name {
            Some(name) => format!("Rules, Skills & MCP · {name}"),
            None => "Rules, Skills & MCP".to_owned(),
        };

        let header = v_flex()
            .px_4()
            .py_3()
            .gap_2p5()
            .border_b_1()
            .border_color(p.border)
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(Icon::new(IconName::Layers).small().text_color(p.accent))
                    .child(
                        div()
                            .flex_1()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(title),
                    )
                    .child(
                        div()
                            .id("ctx-refresh")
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
                            .id("ctx-close")
                            .p_1p5()
                            .rounded(px(6.))
                            .cursor_pointer()
                            .text_color(p.muted_foreground)
                            .hover(|d| d.bg(p.hover).text_color(p.foreground))
                            .child(Icon::new(IconName::X).xsmall())
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    ),
            )
            .child(h_flex().child(tabs));

        let body = if self.loading && self.context.is_none() {
            v_flex()
                .h(px(220.))
                .items_center()
                .justify_center()
                .child(Spinner::new().color(p.muted_foreground))
                .into_any_element()
        } else if let Some(err) = &self.error {
            div()
                .p_4()
                .text_xs()
                .text_color(p.danger)
                .child(err.clone())
                .into_any_element()
        } else if let Some(ctx) = &self.context {
            let mut list = v_flex()
                .id("ctx-scroll")
                .max_h(px(420.))
                .overflow_y_scroll()
                .p_3()
                .gap_1p5();

            match self.section {
                Section::Rules => {
                    for (ix, file) in ctx.rules.iter().enumerate() {
                        let scope_tag = match file.scope {
                            PromptScope::Project => "Project",
                            PromptScope::User => "Global",
                        };
                        let f_open = file.clone();
                        let f_create = file.clone();
                        let can_open = self.thread_id.is_some();
                        list = list.child(
                            h_flex()
                                .id(SharedString::from(format!("ctx-rule-{ix}")))
                                .p_2p5()
                                .gap_2()
                                .items_center()
                                .rounded(px(8.))
                                .border_1()
                                .border_color(p.border)
                                .bg(p.elevated)
                                .when(!file.exists, |d| d.opacity(0.65))
                                .child(
                                    Icon::new(if file.exists {
                                        IconName::FileText
                                    } else {
                                        IconName::FilePlus
                                    })
                                    .small()
                                    .text_color(
                                        if file.exists {
                                            p.accent
                                        } else {
                                            p.faint_foreground
                                        },
                                    ),
                                )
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
                                                        .text_xs()
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .truncate()
                                                        .child(file.name.clone()),
                                                )
                                                .child(
                                                    div()
                                                        .px_1p5()
                                                        .py(px(1.))
                                                        .rounded(px(5.))
                                                        .bg(p.muted)
                                                        .text_size(px(10.))
                                                        .text_color(p.muted_foreground)
                                                        .child(scope_tag),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(p.muted_foreground)
                                                .truncate()
                                                .child(file.description.clone()),
                                        ),
                                )
                                .child(if file.exists && can_open {
                                    div()
                                        .id(SharedString::from(format!("ctx-rule-open-{ix}")))
                                        .px_2p5()
                                        .py_1()
                                        .rounded(px(6.))
                                        .border_1()
                                        .border_color(p.border)
                                        .text_xs()
                                        .cursor_pointer()
                                        .hover(|d| d.bg(p.hover))
                                        .child("Open")
                                        .claims_press()
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.open_file(&f_open, window, cx);
                                        }))
                                        .into_any_element()
                                } else if !file.exists && file.scope == PromptScope::Project {
                                    div()
                                        .id(SharedString::from(format!("ctx-rule-create-{ix}")))
                                        .px_2p5()
                                        .py_1()
                                        .rounded(px(6.))
                                        .bg(p.accent.opacity(0.14))
                                        .text_color(p.accent)
                                        .text_xs()
                                        .font_weight(FontWeight::MEDIUM)
                                        .cursor_pointer()
                                        .hover(|d| d.bg(p.accent.opacity(0.24)))
                                        .child("Create")
                                        .claims_press()
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.create_and_open(&f_create, window, cx);
                                        }))
                                        .into_any_element()
                                } else {
                                    div().into_any_element()
                                }),
                        );
                    }
                }
                Section::Skills => {
                    if ctx.skills.is_empty() {
                        list =
                            list.child(div().p_6().text_xs().text_color(p.faint_foreground).child(
                                "No SKILL.md skills found in project or user skill folders.",
                            ));
                    }
                    for (ix, skill) in ctx.skills.iter().enumerate() {
                        let scope_tag = match skill.scope {
                            PromptScope::Project => "Project",
                            PromptScope::User => "Global",
                        };
                        let f_open = skill.clone();
                        let can_open = self.thread_id.is_some();
                        list = list.child(
                            h_flex()
                                .id(SharedString::from(format!("ctx-skill-{ix}")))
                                .p_2p5()
                                .gap_2()
                                .items_center()
                                .rounded(px(8.))
                                .border_1()
                                .border_color(p.border)
                                .bg(p.elevated)
                                .child(Icon::new(IconName::Sparkles).small().text_color(p.accent))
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
                                                        .text_xs()
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .truncate()
                                                        .child(skill.name.clone()),
                                                )
                                                .child(
                                                    div()
                                                        .px_1p5()
                                                        .py(px(1.))
                                                        .rounded(px(5.))
                                                        .bg(p.muted)
                                                        .text_size(px(10.))
                                                        .text_color(p.muted_foreground)
                                                        .child(scope_tag),
                                                ),
                                        )
                                        .when(!skill.description.is_empty(), |d| {
                                            d.child(
                                                div()
                                                    .text_xs()
                                                    .text_color(p.muted_foreground)
                                                    .truncate()
                                                    .child(skill.description.clone()),
                                            )
                                        }),
                                )
                                .when(can_open, |d| {
                                    d.child(
                                        div()
                                            .id(SharedString::from(format!("ctx-skill-open-{ix}")))
                                            .px_2p5()
                                            .py_1()
                                            .rounded(px(6.))
                                            .border_1()
                                            .border_color(p.border)
                                            .text_xs()
                                            .cursor_pointer()
                                            .hover(|d| d.bg(p.hover))
                                            .child("Open")
                                            .claims_press()
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.open_file(&f_open, window, cx);
                                            })),
                                    )
                                }),
                        );
                    }
                }
                Section::Mcp => {
                    if ctx.mcp_servers.is_empty() {
                        list = list.child(
                            div()
                                .p_6()
                                .text_xs()
                                .text_color(p.faint_foreground)
                                .child("No MCP servers configured in .mcp.json, ~/.claude.json, or ~/.codex/config.toml."),
                        );
                    }
                    for (ix, srv) in ctx.mcp_servers.iter().enumerate() {
                        list = list.child(
                            v_flex()
                                .id(SharedString::from(format!("ctx-mcp-{ix}")))
                                .p_2p5()
                                .gap_1()
                                .rounded(px(8.))
                                .border_1()
                                .border_color(p.border)
                                .bg(p.elevated)
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .items_center()
                                        .child(
                                            Icon::new(IconName::Server)
                                                .small()
                                                .text_color(p.accent),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .text_xs()
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .truncate()
                                                .child(srv.name.clone()),
                                        )
                                        .child(
                                            div()
                                                .px_1p5()
                                                .py(px(1.))
                                                .rounded(px(5.))
                                                .bg(p.muted)
                                                .text_size(px(10.))
                                                .text_color(p.muted_foreground)
                                                .child(srv.transport.clone()),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(11.))
                                                .text_color(p.faint_foreground)
                                                .child(srv.source.clone()),
                                        ),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(p.muted_foreground)
                                        .truncate()
                                        .child(srv.target.clone()),
                                )
                                .when(!srv.env_keys.is_empty(), |d| {
                                    d.child(
                                        div()
                                            .text_size(px(11.))
                                            .text_color(p.faint_foreground)
                                            .child(format!("Env: {}", srv.env_keys.join(", "))),
                                    )
                                }),
                        );
                    }
                }
            }
            list.into_any_element()
        } else {
            div().into_any_element()
        };

        v_flex()
            .bg(p.background)
            .capture_action(cx.listener(|_, _: &Escape, window, cx| window.close_dialog(cx)))
            .child(header)
            .child(body)
    }
}

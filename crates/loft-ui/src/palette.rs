//! Command palette (⌘K): jump to any thread across projects, or run an
//! action — app-wide or on the current thread — with its shortcut shown.

use crate::panel::Tab;
use crate::workspace::QuoteSelection;
use crate::workspace::{
    AddProject, ConnectToComputer, Interrupt, NewChat, NewTab, NewThread, NewWindow, OpenBoard,
    OpenBtw, OpenContextInspector, OpenInbox, OpenIssues, OpenPromptLibrary, OpenSettings,
    ShowBrowser, ShowChanges, ShowDevice, ShowFiles, ShowTerminal, TogglePanel, ToggleSidebar,
    ToggleTerminal, ToggleTheme, WorkspaceView, harness_name,
};
use gpui_kit::assets::IconName;
use gpui_kit::component::command::{Command, CommandGroup, CommandItem, CommandState};
use gpui_kit::component::{IndexPath, WindowExt as _};
use gpui_kit::{
    Action, App, AppContext as _, Context, Entity, ParentElement as _, Styled as _, Window, px,
};
use loft_protocol::{HarnessId, ThreadStatus, ThreadWorkspace};
use std::rc::Rc;

type Run = Rc<dyn Fn(&mut WorkspaceView, &mut Window, &mut Context<WorkspaceView>)>;

struct Entry {
    item: CommandItem,
    run: Run,
}

fn entry(
    label: impl Into<String>,
    icon: IconName,
    action: Option<Box<dyn Action>>,
    run: impl Fn(&mut WorkspaceView, &mut Window, &mut Context<WorkspaceView>) + 'static,
) -> Entry {
    let mut item = CommandItem::new().label(label.into()).icon(icon);
    // The action is only for the shortcut hint; `run` does the work.
    if let Some(action) = action {
        item = item.action(action);
    }
    Entry {
        item,
        run: Rc::new(run),
    }
}

/// Message search results for the palette's current query.
#[derive(Default)]
struct Found {
    seq: u64,
    query: String,
    hits: Vec<Hit>,
}

/// A thread's message that matched, the thread's title, and its computer's
/// store.
#[derive(Clone)]
struct Hit {
    hit: loft_protocol::SearchHit,
    title: String,
    store: Entity<crate::store::AppStore>,
}

/// Called from the workspace's own handlers (while it's being updated), so
/// it reads the store, not the view.
pub fn open(
    view: Entity<WorkspaceView>,
    store: &Entity<crate::store::AppStore>,
    window: &mut Window,
    cx: &mut App,
) {
    open_with(view, store, "", window, cx)
}

/// [`open`], with `query` already typed.
pub fn open_with(
    view: Entity<WorkspaceView>,
    store: &Entity<crate::store::AppStore>,
    query: &str,
    window: &mut Window,
    cx: &mut App,
) {
    // What is selected in the conversation now (opening the palette moves
    // the focus): it can be quoted from here.
    let selected = gpui_kit::base::TextSelection::selected_text(window, cx);
    let stores = crate::windows::stores_in(window.window_handle(), cx);
    let groups = Rc::new(build(store, &stores, selected.trim(), cx));
    let state = cx.new(|cx| CommandState::new(window, cx));
    if !query.is_empty() {
        state.update(cx, |s, cx| s.set_query(query, window, cx));
    }
    let found = cx.new(|_| Found::default());
    let focus = state.clone();
    let stores = Rc::new(stores);
    window.open_dialog(cx, move |dialog, window, cx| {
        let view = view.clone();
        // What's typed also searches every thread's messages: those hits
        // go after the threads whose titles match.
        let mut all: Vec<(String, Rc<Vec<Entry>>)> = groups
            .iter()
            .map(|(label, entries)| (label.clone(), entries.clone()))
            .collect();
        let messages = message_entries(&found, cx);
        if !messages.is_empty() {
            let at = all
                .iter()
                .position(|(l, _)| l == "Threads")
                .map_or(0, |i| i + 1);
            all.insert(at, ("Messages".to_owned(), Rc::new(messages)));
        }
        let all = Rc::new(all);
        let mut command = Command::new(&state)
            .placeholder("Search threads, messages, settings and commands…")
            .bordered(false)
            .max_h(px(460.))
            .footer(|_, _, cx| key_hints(cx));
        for (label, entries) in all.iter() {
            command = command.group(
                CommandGroup::new()
                    .label(label.clone())
                    .items(entries.iter().map(|e| e.item.clone())),
            );
        }
        let (found_q, stores_q) = (found.clone(), stores.clone());
        // Esc clears what's typed, then closes (the field would otherwise
        // keep the key to itself).
        let esc_state = state.clone();
        use gpui_kit::InteractiveElement as _;
        let esc =
            gpui_kit::div().capture_key_down(move |event: &gpui_kit::KeyDownEvent, window, cx| {
                if event.keystroke.key != "escape" {
                    return;
                }
                cx.stop_propagation();
                if esc_state.read(cx).query(cx).is_empty() {
                    window.close_dialog(cx);
                } else {
                    esc_state.update(cx, |s, cx| s.set_query("", window, cx));
                }
            });
        let narrow = crate::theme::is_narrow(window);
        dialog
            .w(crate::theme::dialog_width(window, 640.))
            .p_0()
            .overflow_hidden()
            .margin_top(px(if narrow { 24. } else { 96. }))
            .close_button(false)
            .child(
                esc.child(
                    command
                        .on_query(move |query, window, cx| {
                            search_messages(&found_q, &stores_q, query, window, cx)
                        })
                        .on_confirm(move |ix: IndexPath, window, cx| {
                            let Some(run) = all
                                .get(ix.section)
                                .and_then(|(_, entries)| entries.get(ix.row))
                                .map(|e| e.run.clone())
                            else {
                                return;
                            };
                            window.close_dialog(cx);
                            view.update(cx, |v, cx| run(v, window, cx));
                        }),
                ),
            )
    });
    focus.update(cx, |s, cx| s.focus(window, cx));
}

/// "↑ ↓ Navigate · Enter Select · Esc Close" under the list.
pub(crate) fn key_hints(cx: &App) -> gpui_kit::AnyElement {
    key_hints_with_back(cx, false)
}

/// The key hints, with "Backspace Back" when there's a step to go back to.
pub(crate) fn key_hints_with_back(cx: &App, back: bool) -> gpui_kit::AnyElement {
    key_hints_for(cx, back, false)
}

/// The key hints; `computers`: Tab goes to the next computer.
pub(crate) fn key_hints_for(cx: &App, back: bool, computers: bool) -> gpui_kit::AnyElement {
    use gpui_kit::component::Sizable as _;
    use gpui_kit::prelude::FluentBuilder as _;
    use gpui_kit::{IntoElement as _, div};
    let p = crate::theme::Palette::of(cx);
    let key = |child: gpui_kit::AnyElement| {
        div()
            .h(px(18.))
            .min_w(px(18.))
            .px(px(4.))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(4.))
            .bg(p.muted)
            .border_1()
            .border_color(p.border)
            .text_color(p.foreground)
            .child(child)
    };
    let word = |w: &'static str| div().child(w).into_any_element();
    let icon = |i: IconName| {
        gpui_kit::component::Icon::new(i)
            .xsmall()
            .into_any_element()
    };
    let hint = |keys: Vec<gpui_kit::AnyElement>, what: &'static str| {
        gpui_kit::component::h_flex()
            .gap_1()
            .items_center()
            .children(keys.into_iter().map(key))
            .child(div().ml(px(2.)).child(what))
    };
    gpui_kit::component::h_flex()
        .w_full()
        .gap_4()
        .px_3()
        .py_2()
        .items_center()
        .border_t_1()
        .border_color(p.border)
        .text_xs()
        .text_color(p.muted_foreground)
        .child(hint(
            vec![icon(IconName::ArrowUp), icon(IconName::ArrowDown)],
            "Navigate",
        ))
        .child(hint(vec![word("Enter")], "Select"))
        .when(computers, |d| {
            d.child(hint(vec![word("Tab")], "Switch computer"))
        })
        .when(back, |d| d.child(hint(vec![word("Backspace")], "Back")))
        .child(hint(vec![word("Esc")], "Close"))
        .into_any_element()
}

/// Ask the core which threads' messages mention `query` (after a pause).
fn search_messages(
    found: &Entity<Found>,
    stores: &[Entity<crate::store::AppStore>],
    query: &str,
    window: &mut Window,
    cx: &mut App,
) {
    let query = query.trim().to_owned();
    let seq = found.update(cx, |f, _| {
        f.seq += 1;
        if query.chars().count() < 2 {
            f.hits.clear();
            f.query.clear();
        }
        f.seq
    });
    if query.chars().count() < 2 {
        window.refresh();
        return;
    }
    for (ix, store) in stores.iter().enumerate() {
        let Some(client) = store.read(cx).client() else {
            continue;
        };
        let (found, store, query) = (found.clone(), store.clone(), query.clone());
        window
            .spawn(cx, async move |cx| {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(140))
                    .await;
                if cx.update(|_, cx| found.read(cx).seq != seq).unwrap_or(true) {
                    return;
                }
                let result = client
                    .request(loft_protocol::Request::SearchThreads {
                        query: query.clone(),
                        limit: 30,
                    })
                    .await;
                let _ = cx.update(|window, cx| {
                    if found.read(cx).seq != seq {
                        return;
                    }
                    let titles: std::collections::HashMap<_, _> = store
                        .read(cx)
                        .workspace
                        .threads
                        .iter()
                        .map(|t| (t.id.clone(), t.title.clone()))
                        .collect();
                    let hits = match result {
                        Ok(loft_protocol::Response::SearchHits { hits }) => hits,
                        _ => Vec::new(),
                    };
                    let hits: Vec<Hit> = hits
                        .into_iter()
                        .filter_map(|hit| {
                            let title = titles.get(&hit.thread_id)?.clone();
                            // Those already show under Threads.
                            (!title.to_lowercase().contains(&query.to_lowercase())).then(|| Hit {
                                hit,
                                title,
                                store: store.clone(),
                            })
                        })
                        .collect();
                    found.update(cx, |f, _| {
                        // The first computer to answer clears what the last
                        // query found; the others add theirs.
                        if f.query != query {
                            f.hits.clear();
                        }
                        // One asked twice (the same query again) answers anew.
                        f.hits.retain(|h| h.store != store);
                        // This computer's first, however late it is.
                        let at = if ix == 0 { 0 } else { f.hits.len() };
                        f.hits.splice(at..at, hits);
                        f.query = query;
                    });
                    window.refresh();
                });
            })
            .detach();
    }
}

/// A thread in the palette: its agent's logo, title and project.
fn thread_row(
    title: &str,
    project: &str,
    harness: &HarnessId,
    fork: bool,
    branch: bool,
    computer: Option<String>,
    cx: &App,
) -> gpui_kit::AnyElement {
    use gpui_kit::component::Sizable as _;
    use gpui_kit::{IntoElement as _, Styled as _, div, prelude::FluentBuilder as _};
    let p = crate::theme::Palette::of(cx);
    let mark = |icon: IconName| {
        gpui_kit::component::Icon::new(icon)
            .xsmall()
            .text_color(p.faint_foreground)
    };
    gpui_kit::component::h_flex()
        .w_full()
        .gap_2()
        .items_center()
        .child(crate::brand::agent_logo(harness.as_str(), px(15.), &p))
        .child(div().min_w_0().truncate().child(title.to_owned()))
        .when(fork, |d| d.child(mark(IconName::GitFork)))
        .when(branch, |d| d.child(mark(IconName::GitBranch)))
        .child(
            div()
                .flex_none()
                .text_sm()
                .text_color(p.muted_foreground)
                .child(project.to_owned()),
        )
        .children(computer.map(|name| crate::workspace::computer_tag(name, true, &p).text_xs()))
        .into_any_element()
}

/// The palette rows for message hits.
fn message_entries(found: &Entity<Found>, cx: &App) -> Vec<Entry> {
    let found = found.read(cx);
    found
        .hits
        .iter()
        .map(|Hit { hit, title, store }| {
            let (hit2, title2, store) = (hit.clone(), title.clone(), store.clone());
            let (id, item) = (hit.thread_id.clone(), hit.item_id.clone());
            Entry {
                item: CommandItem::new()
                    .label(title.clone())
                    // It matched the query that found it.
                    .keywords([found.query.clone()])
                    .child(move |_, cx| message_row(&hit2, &title2, cx)),
                run: Rc::new(move |_, _, cx| {
                    let (id, item) = (id.clone(), item.clone());
                    store.update(cx, |s, cx| s.select_thread(id.clone(), cx));
                    let thread = store.update(cx, |s, cx| s.ensure_thread(&id, cx));
                    thread.update(cx, |t, cx| t.reveal(item, cx));
                }),
            }
        })
        .collect()
}

fn message_row(hit: &loft_protocol::SearchHit, title: &str, cx: &App) -> gpui_kit::AnyElement {
    use gpui_kit::{FontWeight, IntoElement as _, Styled as _, div};
    let p = crate::theme::Palette::of(cx);
    let text = hit.snippet.clone();
    let ok = hit.start <= hit.end
        && hit.end <= text.len()
        && text.is_char_boundary(hit.start)
        && text.is_char_boundary(hit.end);
    let styled = gpui_kit::StyledText::new(text).with_highlights(ok.then(|| {
        (
            hit.start..hit.end,
            gpui_kit::HighlightStyle {
                color: Some(p.foreground),
                font_weight: Some(FontWeight::SEMIBOLD),
                background_color: Some(p.accent.opacity(0.22)),
                ..Default::default()
            },
        )
    }));
    gpui_kit::component::h_flex()
        .w_full()
        .gap_2()
        .items_center()
        .child(
            gpui_kit::component::Icon::new(if hit.from_user {
                IconName::User
            } else {
                IconName::MessageSquare
            })
            .text_color(p.muted_foreground),
        )
        .child(
            gpui_kit::component::v_flex()
                .flex_1()
                .min_w_0()
                .child(div().truncate().child(title.to_owned()))
                .child(
                    div()
                        .truncate()
                        .text_xs()
                        .text_color(p.muted_foreground)
                        .child(styled),
                ),
        )
        .into_any_element()
}

fn build(
    store: &Entity<crate::store::AppStore>,
    stores: &[Entity<crate::store::AppStore>],
    selected_text: &str,
    cx: &App,
) -> Vec<(String, Rc<Vec<Entry>>)> {
    let store_entity = store.clone();
    let store = store.read(cx);
    let selected = store
        .selected
        .as_ref()
        .and_then(|id| store.workspace.threads.iter().find(|t| &t.id == id))
        .cloned();
    let mut groups = Vec::new();

    // Threads, most recent first, every computer's together.
    let mut threads: Vec<(i64, Entry)> = Vec::new();
    for entity in stores {
        let store = entity.read(cx);
        let computer = store.computer();
        let listed = store
            .workspace
            .threads
            .iter()
            .filter(|t| t.status != ThreadStatus::Archived)
            .filter(|t| t.is_started() || t.parent.is_some() || t.draft_text().is_some());
        threads.extend(listed.map(|t| {
            let project = store
                .workspace
                .projects
                .iter()
                .find(|p| p.id == t.project_id)
                .map(|p| p.name.clone())
                .unwrap_or_default();
            let mut keywords = vec![project.clone(), harness_name(&t.harness).to_owned()];
            keywords.extend(t.workspace.branch().map(str::to_owned));
            keywords.extend(computer.clone());
            let (on, id, computer) = (entity.clone(), t.id.clone(), computer.clone());
            let (title, harness) = (t.title.clone(), t.harness.clone());
            let (fork, branch) = (t.parent.is_some(), t.workspace.branch().is_some());
            let entry = Entry {
                item: CommandItem::new()
                    .label(format!("{} — {project}", t.title))
                    .keywords(keywords)
                    .child(move |_, cx| {
                        let computer = computer.clone();
                        thread_row(&title, &project, &harness, fork, branch, computer, cx)
                    }),
                run: Rc::new(move |_, _, cx| {
                    let id = id.clone();
                    on.update(cx, |s, cx| s.select_thread(id, cx));
                }),
            };
            (t.updated_at_ms, entry)
        }));
    }
    threads.sort_by_key(|(at, _)| std::cmp::Reverse(*at));
    let threads: Vec<Entry> = threads.into_iter().map(|(_, entry)| entry).collect();
    if !threads.is_empty() {
        groups.push(("Threads".to_owned(), Rc::new(threads)));
    }

    if let Some(t) = selected {
        let running = matches!(
            t.status,
            ThreadStatus::Running | ThreadStatus::WaitingApproval
        );
        let mut items = Vec::new();
        // Only while something is selected in the conversation.
        if !selected_text.is_empty() {
            let text = selected_text.to_owned();
            items.push(entry(
                "Quote selection in message",
                IconName::TextQuote,
                Some(Box::new(QuoteSelection)),
                move |v, window, cx| v.quote_text(&text, window, cx),
            ));
        }
        if running {
            items.push(entry(
                "Stop turn",
                IconName::Square,
                Some(Box::new(Interrupt)),
                |v, _, cx| v.interrupt(cx),
            ));
        }
        // The project's actions (`.agentloft/config.toml`).
        for action in store.project_actions(&t.project_id).iter() {
            let (id, name) = (t.id.clone(), action.name.clone());
            let mut e = entry(
                format!("Run: {}", action.name),
                action.icon,
                None,
                move |v, window, cx| v.run_action(id.clone(), name.clone(), window, cx),
            );
            e.item = e
                .item
                .keywords(["action".to_owned(), action.command.clone()]);
            items.push(e);
        }
        for (h, name) in store.available_harnesses_all() {
            let id = t.id.clone();
            items.push(entry(
                format!("Fork with {name}"),
                IconName::GitFork,
                None,
                move |v, _, cx| {
                    let id = id.clone();
                    let h = h.clone();
                    v.store
                        .update(cx, |s, cx| s.fork_thread(id, HarnessId(h), None, cx));
                },
            ));
        }
        let id = t.id.clone();
        items.push(entry(
            "Open in new pane",
            IconName::Columns2,
            None,
            move |v, _, cx| {
                let id = id.clone();
                v.store.update(cx, |s, cx| s.open_pane(id, cx));
            },
        ));
        if let ThreadWorkspace::Worktree { base, .. } = &t.workspace
            && !running
        {
            let id = t.id.clone();
            items.push(entry(
                format!("Merge into {base}"),
                IconName::GitMerge,
                None,
                move |v, _, cx| {
                    let id = id.clone();
                    v.store.update(cx, |s, cx| s.merge_thread(id, cx));
                },
            ));
            let id = t.id.clone();
            items.push(entry(
                "Create pull request",
                IconName::GitPullRequest,
                None,
                move |v, _, cx| {
                    let id = id.clone();
                    v.store.update(cx, |s, cx| s.create_pull_request(id, cx));
                },
            ));
            if t.pull_request.is_some() {
                items.push(entry(
                    "Inspect pull request / fix CI & reviews",
                    IconName::GitPullRequest,
                    None,
                    |v, window, cx| v.open_pr_dialog(window, cx),
                ));
            }
            if t.landed {
                let id = t.id.clone();
                items.push(entry(
                    "Clean up worktree",
                    IconName::Trash,
                    None,
                    move |v, _, cx| {
                        let id = id.clone();
                        v.store.update(cx, |s, cx| s.clean_up_worktree(id, cx));
                    },
                ));
            }
        }
        if let ThreadWorkspace::Released { tip: Some(_), .. } = &t.workspace {
            let id = t.id.clone();
            items.push(entry(
                "Restore branch",
                IconName::GitBranch,
                None,
                move |v, _, cx| {
                    let id = id.clone();
                    v.store.update(cx, |s, cx| s.restore_branch(id, cx));
                },
            ));
        }
        let id = t.id.clone();
        items.push(entry(
            "Archive thread",
            IconName::Archive,
            None,
            move |v, _, cx| {
                let id = id.clone();
                v.store.update(cx, |s, cx| s.archive_thread(id, false, cx));
            },
        ));
        groups.push(("This thread".to_owned(), Rc::new(items)));
    }

    let inbox_count: usize = stores
        .iter()
        .map(|s| crate::inbox::attention_count(s.read(cx)))
        .sum();
    let inbox_label = if inbox_count > 0 {
        format!("Needs-attention inbox ({inbox_count})")
    } else {
        "Needs-attention inbox".to_owned()
    };
    let mut app = vec![
        entry(
            inbox_label,
            IconName::Inbox,
            Some(Box::new(OpenInbox)),
            |v, _, cx| v.open_inbox(cx),
        ),
        entry(
            "Kanban thread board",
            IconName::Columns3,
            Some(Box::new(OpenBoard)),
            |v, _, cx| v.open_board(cx),
        ),
        entry(
            "Quick side-chat (/btw)…",
            IconName::Sparkles,
            Some(Box::new(OpenBtw)),
            |v, window, cx| v.open_btw(None, window, cx),
        ),
        entry(
            "Rules, skills & MCP servers…",
            IconName::Layers,
            Some(Box::new(OpenContextInspector)),
            |v, window, cx| v.open_context_inspector(window, cx),
        ),
        entry(
            "Start thread from GitHub issue…",
            IconName::CircleDot,
            Some(Box::new(OpenIssues)),
            |v, window, cx| v.open_issue_picker(window, cx),
        ),
        entry(
            "Prompt library…",
            IconName::BookOpen,
            Some(Box::new(OpenPromptLibrary)),
            |v, window, cx| v.open_prompt_library(false, window, cx),
        ),
        entry(
            "Save current draft as prompt…",
            IconName::BookmarkPlus,
            None,
            |v, window, cx| v.open_prompt_library(true, window, cx),
        ),
        entry(
            "Run verification checks (/verify)",
            IconName::Play,
            None,
            |v, window, cx| v.run_verify(window, cx),
        ),
        entry(
            "New thread",
            IconName::SquarePen,
            Some(Box::new(NewThread)),
            |v, _, cx| v.new_thread(None, cx),
        ),
        entry(
            "New chat (no project)",
            IconName::MessageSquarePlus,
            Some(Box::new(NewChat)),
            |v, _, cx| v.store.update(cx, |s, cx| s.new_chat(cx)),
        ),
        entry(
            "New pane",
            IconName::Columns2,
            Some(Box::new(NewTab)),
            |v, _, cx| v.new_pane(cx),
        ),
        entry(
            "New window",
            IconName::Plus,
            Some(Box::new(NewWindow)),
            |_, _, cx| {
                crate::windows::open(None, crate::windows::Placement::Window, cx);
            },
        ),
        entry(
            "Add project…",
            IconName::FolderPlus,
            Some(Box::new(AddProject)),
            |v, window, cx| {
                v.add_project_here_or_there(window, cx);
            },
        ),
        entry(
            "Show files",
            IconName::FolderTree,
            Some(Box::new(ShowFiles)),
            |v, w, cx| v.show_tab(Tab::Files, w, cx),
        ),
        entry(
            "Show changes",
            IconName::GitCompare,
            Some(Box::new(ShowChanges)),
            |v, w, cx| v.show_tab(Tab::Changes, w, cx),
        ),
        entry(
            "Toggle terminal",
            IconName::PanelBottom,
            Some(Box::new(ToggleTerminal)),
            |v, w, cx| v.toggle_terminal(w, cx),
        ),
        entry(
            "Show terminal in side panel",
            IconName::SquareTerminal,
            Some(Box::new(ShowTerminal)),
            |v, w, cx| v.show_tab(Tab::Terminal, w, cx),
        ),
        entry(
            "Show browser",
            IconName::Globe,
            Some(Box::new(ShowBrowser)),
            |v, w, cx| v.show_tab(Tab::Browser, w, cx),
        ),
        entry(
            "Toggle sidebar",
            IconName::PanelLeft,
            Some(Box::new(ToggleSidebar)),
            |v, _, cx| {
                v.sidebar_open = !v.sidebar_open;
                cx.notify();
            },
        ),
        entry(
            "Toggle panel",
            IconName::PanelRight,
            Some(Box::new(TogglePanel)),
            |v, _, cx| {
                v.panel_open = !v.panel_open;
                cx.notify();
            },
        ),
        entry(
            "Toggle light/dark",
            IconName::Moon,
            Some(Box::new(ToggleTheme)),
            |_, _, cx| crate::theme::toggle_mode(cx),
        ),
        entry(
            "Settings",
            IconName::Settings,
            Some(Box::new(OpenSettings)),
            |v, _, cx| v.open_settings(cx),
        ),
    ];
    // Simulators and emulators go where the browser may (ADR-0020).
    if store.pages_allowed() {
        app.push(entry(
            "Show device (simulator or emulator)",
            IconName::Smartphone,
            Some(Box::new(ShowDevice)),
            |v, w, cx| v.show_tab(Tab::Device, w, cx),
        ));
    }
    // Another computer's Agentloft opens in a window of the desktop app.
    if !crate::host::IS_WEB {
        app.insert(
            4,
            entry(
                "Connect to another computer over SSH…",
                IconName::Server,
                Some(Box::new(ConnectToComputer)),
                |_, window, cx| crate::remote::open(window, cx),
            ),
        );
    }
    groups.push(("Agentloft".to_owned(), Rc::new(app)));

    // Projects: start a thread in one.
    let projects: Vec<Entry> = stores
        .iter()
        .flat_map(|on| {
            let store = on.read(cx);
            store
                .workspace
                .projects
                .iter()
                .filter(|p| !store.is_chats(p))
                .map(move |p| (on, p))
        })
        .map(|(on, p)| {
            let (store, id) = (on.clone(), p.id.clone());
            let label = match on.read(cx).computer() {
                Some(computer) => format!("New thread in {} on {computer}", p.name),
                None => format!("New thread in {}", p.name),
            };
            let mut e = entry(label, IconName::FolderOpen, None, move |_, _, cx| {
                let id = id.clone();
                store.update(cx, |s, cx| s.new_thread(id, cx))
            });
            e.item = e.item.keywords(["project".to_owned(), p.root_path.clone()]);
            e
        })
        .collect();
    if !projects.is_empty() {
        groups.push(("Projects".to_owned(), Rc::new(projects)));
    }

    // Settings: each opens its page.
    let mut settings: Vec<Entry> = crate::settings::FINDABLE
        .iter()
        .map(|f| {
            let (section, store) = (f.section, store_entity.clone());
            let mut e = entry(
                format!("{} › {}", f.section.label(), f.label),
                f.section.icon(),
                None,
                move |_, _, cx| crate::settings::open(store.clone(), Some(section), cx),
            );
            e.item = e.item.keywords(
                std::iter::once("settings".to_owned())
                    .chain(f.keywords.split(' ').map(str::to_owned)),
            );
            e
        })
        .collect();
    for &(id, name) in crate::settings::agents() {
        let store = store_entity.clone();
        let mut e = entry(
            format!("Agents › {name}"),
            IconName::Bot,
            None,
            move |_, _, cx| crate::settings::open_agent(store.clone(), id, cx),
        );
        e.item = e.item.keywords(
            [
                "settings",
                "agent",
                "model",
                "effort",
                "permissions",
                "binary",
                "environment",
            ]
            .map(str::to_owned),
        );
        settings.push(e);
    }
    groups.push(("Settings".to_owned(), Rc::new(settings)));

    // Themes: switch at once.
    let current = crate::theme::palette_id(cx);
    let paths = store.paths().clone();
    let themes: Vec<Entry> = crate::themes::all(&paths.home)
        .into_iter()
        .map(|t| {
            let (id, paths) = (t.id.clone(), paths.clone());
            let mut e = entry(
                format!("Theme: {}", t.name),
                IconName::Palette,
                None,
                move |_, _, cx| {
                    let value = loft_config::SettingValue::Str(id.clone());
                    if crate::host::write_setting(&paths, &["ui", "palette"], value).is_ok() {
                        crate::theme::reload_if_changed(cx);
                    }
                },
            );
            e.item = e
                .item
                .keywords(["theme", "colours", "colors", "appearance"].map(str::to_owned))
                .checked(current.as_deref() == Some(t.id.as_str()));
            e
        })
        .collect();
    groups.push(("Themes".to_owned(), Rc::new(themes)));
    groups
}

# ADR-0012: Multiple windows and user-defined window groups

- **Status:** Accepted
- **Date:** 2026-11-08 (revised 2026-11-09: groups are not tied to projects)

## Context
The product owner wants multiple windows, with groups of windows shown as tabs. **A group is a chat workspace:** it can hold agents (threads) from **different projects**, for example a Claude thread in `api/` next to a Codex thread in `web/`.

GPUI supports multiple windows (`cx.open_window`). Zed `main` also exposes macOS native window tabbing:
- `WindowOptions.tabbing_identifier`: windows that share an identifier merge into one tabbed window.
- `SystemWindowTabController`.

Both were verified in `crates/gpui/src/platform.rs` and `window.rs` on 2026-11-08.

## Decision
- **A tab is one thread**, from any project. The sidebar lists all projects and their threads.
  - Opening a thread adds it as a tab in the current group, or in a new window (⌘⇧O; setting `ui.open_thread_in`).
- **Window groups are first-class and user-defined.** The `window_groups` table stores, per group:
  - `id`
  - `name`
  - ordered `tabs` (thread ids)
  - `active_tab`
  - `frame`
  - `client_key`
- **Group actions:** new, rename, close (threads keep running), reopen recent, and move a tab to another group (menu or drag).
  - On first launch there is one group, "Main".
- **macOS:** each group's windows share `tabbing_identifier = "group:<uuid>"`, so they merge into one native tabbed window. Dragging a tab out creates a new group; dropping it onto another group's window moves it. GPUI's tab callbacks keep the table in sync.
- **Linux and Windows:** an in-app tab strip with the same group model.
- **Shared state:** all windows share one `loft-client` connection and store. Per-thread GPUI entities are shared, so the same thread open in two groups stays in sync while streaming.
- **Restore:** groups, tab order, frames and per-tab UI state (scroll, dock layout) are restored on launch. Remote clients have their own `client_key` and their own groups ([ADR-0014](0014-remote-access-tailscale.md)). Tabs can mix local and remote threads, and each shows an environment badge.

## Computers in one window (2026-12-29)
Connecting to another computer over SSH used to open a window that showed only that computer. Now every window lists every connected computer's threads in one sidebar, each other computer's with its icon and name, and picking one shows it in the same window.

- **A store and a workspace view per computer, one view drawn** (`crates/loft-ui/src/computers.rs`). A view never has to ask which daemon a thread is on: its composer, side panel, terminals and browser tabs are its computer's. The alternative, one store with several connections, would have put that question in every request the UI makes.
- **Only what lists threads looks at all the stores** (`windows::stores_in`): the sidebar and its search, ⌘K, the Inbox and the Board. Everything done to a row goes to that row's store. Ids are UUIDs, so lists can be merged as they are.
- **Picking brings the computer forward.** `AppStore::select_thread` is the person's pick and emits `StoreEvent::Front`; `show_thread` only changes what that computer shows (on connecting, or after an archive) and never switches the window. The view going out hands over how the window looks (`Look`: sidebar, search, scroll, panel and dock).
- **The new-thread picker lists one computer at a time** (`new_in.rs`), with the computers as tabs above its search (`computers::tabs`, the Automations page's too): the one in front first, Tab for the next, what's typed kept. All computers' projects in one list was tried first: two "No project" rows, the same project twice and an address on every line.
- **A computer can be given a name** (`remote::rename`: the picker's pencil, Settings ▸ Other computers): kept by host in `ui-computer-names.json` on this computer, and shown instead of its own name everywhere (`AppStore::computer`). Its own Agentloft isn't told.
- **Which computers are connected is the app's**, not a window's: kept in `ui-computers.json`, connected to again at launch, until Disconnect. What each showed is in the window's session (`others`, `front`). A saved window on another computer from an earlier version joins the first window.
- One out of reach is retried every 30 s at most while it is shown, every 5 minutes at most otherwise, and at once when the app is activated or it is picked.
- **Not done:** panes side by side are one computer's (dropping another computer's thread on a pane opens it on its own computer); automations are listed a computer at a time; @-mentioning a thread of another computer (its agent couldn't read it).

## Consequences
**Benefits**
- Matches how people actually work: one task can span several repos and agents.
- Native macOS feel.
- Consistent state across windows for free.

**Costs**
- We must reconcile native tab drag-and-drop with the `window_groups` table.
- Native tabbing relies on GPUI's macOS implementation, which may have rough edges.
- A thread can appear in several groups at once. That is allowed, because they are views and not owners.

## Alternatives considered
- **One group per project.** Rejected by the product owner, because tasks span projects.
- **Custom in-app tabs everywhere.** Consistent across platforms, but less native on macOS. Kept as the fallback for other platforms.
- **Single window with a Dock.** Doesn't meet the requirement.

## References
- Zed `crates/gpui/src/platform.rs` (`tabbing_identifier`, `SystemWindowTab`)
- Zed `crates/gpui/src/window.rs` (`SystemWindowTabController`)

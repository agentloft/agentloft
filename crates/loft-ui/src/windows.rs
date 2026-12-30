//! Windows (PLAN M5). Every window is a full workspace with daemon
//! connections and a selection of its own. It shows this computer's threads
//! and those of every other computer connected to over SSH, in one sidebar
//! (`computers.rs`): which computers those are is the app's, not a window's.

use crate::computers::Computers;
use crate::panel::device_tabs::DeviceTab;
use crate::store::{AppStore, ConnState};
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Bounds, Entity, Global, TitlebarOptions, WeakEntity,
    Window, WindowBounds, WindowOptions, point, px, size,
};
use loft_config::Paths;
use loft_protocol::ThreadId;

/// Process-wide context every window needs to start its store.
pub struct AppEnv {
    pub runtime: crate::host::Runtime,
    pub paths: Paths,
    open: Vec<Open>,
    /// The SSH hosts connected to: every window lists their threads.
    hosts: Vec<String>,
    /// A connection to this computer's daemon for Settings, when no window
    /// has one.
    local: Option<Entity<AppStore>>,
}

/// An open workspace window.
#[derive(Clone)]
struct Open {
    window: AnyWindowHandle,
    computers: Option<WeakEntity<Computers>>,
    /// Its computers' stores, and which of them it shows.
    stores: Vec<WeakEntity<AppStore>>,
    front: usize,
}

impl Open {
    fn stores(&self) -> impl Iterator<Item = Entity<AppStore>> {
        self.stores.iter().filter_map(WeakEntity::upgrade)
    }

    /// Not closed: a window's stores go with it.
    fn is_open(&self) -> bool {
        self.stores().next().is_some()
    }
}
impl Global for AppEnv {}

pub fn init(runtime: crate::host::Runtime, paths: Paths, cx: &mut App) {
    #[cfg(not(target_arch = "wasm32"))]
    crate::host::init(cx);
    cx.set_global(AppEnv {
        runtime,
        paths,
        open: Vec::new(),
        hosts: Vec::new(),
        local: None,
    });
    // Remember the windows and tab groups for next launch.
    cx.on_app_quit(|cx| {
        save_session(cx);
        async {}
    })
    .detach();
}

fn open_as(window: AnyWindowHandle, cx: &App) -> Option<&Open> {
    cx.try_global::<AppEnv>()?
        .open
        .iter()
        .find(|open| open.window == window)
}

/// The store of the computer `window` shows.
pub(crate) fn store_of(window: &Window, cx: &App) -> Option<Entity<AppStore>> {
    let open = open_as(window.window_handle(), cx)?;
    open.stores.get(open.front)?.upgrade()
}

/// The stores of every computer whose threads `window` lists: this
/// computer's first, then the others as they were connected.
pub(crate) fn stores_in(window: AnyWindowHandle, cx: &App) -> Vec<Entity<AppStore>> {
    open_as(window, cx)
        .map(|open| open.stores().collect())
        .unwrap_or_default()
}

/// Every store of every window.
pub(crate) fn stores(cx: &App) -> Vec<Entity<AppStore>> {
    cx.try_global::<AppEnv>()
        .map(|env| env.open.iter().flat_map(Open::stores).collect())
        .unwrap_or_default()
}

/// `window` has these stores now, the one at `front` shown.
pub(crate) fn note_stores(
    window: AnyWindowHandle,
    stores: Vec<WeakEntity<AppStore>>,
    front: usize,
    cx: &mut App,
) {
    let env = cx.global_mut::<AppEnv>();
    match env.open.iter_mut().find(|open| open.window == window) {
        Some(open) => {
            open.stores = stores;
            open.front = front;
        }
        None => {
            env.open.retain(Open::is_open);
            env.open.push(Open {
                window,
                computers: None,
                stores,
                front,
            });
        }
    }
}

/// Every open workspace window.
pub(crate) fn all(cx: &App) -> Vec<AnyWindowHandle> {
    cx.try_global::<AppEnv>()
        .map(|env| env.open.iter().map(|open| open.window).collect())
        .unwrap_or_default()
}

/// The workspace window in front, else any of them.
pub(crate) fn front(cx: &App) -> Option<AnyWindowHandle> {
    let open = all(cx);
    cx.active_window()
        .filter(|active| open.contains(active))
        .or_else(|| open.first().copied())
}

/// Re-render every workspace window (e.g. a tab's title changed).
pub fn refresh_all(cx: &mut App) {
    let handles: Vec<AnyWindowHandle> = cx
        .try_global::<AppEnv>()
        .map(|env| env.open.iter().map(|open| open.window).collect())
        .unwrap_or_default();
    for handle in handles {
        let _ = handle.update(cx, |_, window, _| window.refresh());
    }
}

/// One window in the saved session: its focused thread and its panes.
/// (`group` is from when windows were native tabs: a group's threads now
/// open as panes of one window.)
#[derive(Default, serde::Serialize, serde::Deserialize)]
struct SavedWindow {
    thread: Option<ThreadId>,
    #[serde(default)]
    group: usize,
    /// Before columns: the panes, one per column.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    panes: Vec<ThreadId>,
    /// Columns of stacked panes.
    #[serde(default)]
    layout: Vec<Vec<ThreadId>>,
    /// Before windows listed several computers: the SSH host this one
    /// showed. Read as one of the computers connected to.
    #[serde(default, skip_serializing)]
    remote: Option<String>,
    /// Before Device tabs: the one device each thread's Device panel
    /// showed (ADR-0020). Read, and saved as `device_tabs` from then on.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    devices: Vec<(ThreadId, loft_protocol::DeviceId)>,
    /// Each thread's Device tabs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    device_tabs: Vec<(ThreadId, Vec<DeviceTab>)>,
    /// What it showed of each other computer.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    others: Vec<(String, Showing)>,
    /// The other computer that was in front, if one was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    front: Option<String>,
}

/// What a window shows of one computer.
#[derive(Clone, Default, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
struct Showing {
    thread: Option<ThreadId>,
    #[serde(default)]
    layout: Vec<Vec<ThreadId>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    device_tabs: Vec<(ThreadId, Vec<DeviceTab>)>,
}

impl Showing {
    fn of(store: &AppStore) -> Self {
        Self {
            thread: store.selected.clone(),
            layout: store.layout.clone(),
            device_tabs: store
                .device_tabs
                .iter()
                .map(|(t, d)| (t.clone(), d.clone()))
                .collect(),
        }
    }

    fn restore(self, store: &Entity<AppStore>, cx: &mut App) {
        store.update(cx, |s, cx| {
            if let Some(thread) = &self.thread {
                s.show_thread(thread.clone(), cx);
            }
            for id in self.layout.iter().flatten() {
                s.ensure_thread(id, cx);
            }
            s.layout = self.layout;
            s.device_tabs.extend(self.device_tabs);
            if let Some(thread) = self.thread
                && s.pane_at(&thread).is_none()
            {
                s.layout.push(vec![thread]);
            }
            cx.notify();
        });
    }

    /// Show `other`'s panes and Device tabs too.
    fn join(&mut self, other: Self) {
        self.thread = self.thread.take().or(other.thread);
        for (thread, tabs) in other.device_tabs {
            if !self.device_tabs.iter().any(|(t, _)| *t == thread) {
                self.device_tabs.push((thread, tabs));
            }
        }
        for col in other.layout {
            let col: Vec<ThreadId> = col
                .into_iter()
                .filter(|id| !self.layout.iter().flatten().any(|shown| shown == id))
                .collect();
            if !col.is_empty() {
                self.layout.push(col);
            }
        }
    }
}

/// What a window opens with.
#[derive(Clone, Default, Debug, PartialEq)]
struct Opening {
    here: Showing,
    others: Vec<(String, Showing)>,
    /// The other computer to show first (`None`: this one).
    front: Option<String>,
}

/// The windows to open for a saved session. Ones that were tabs of one
/// group come back as panes of one window, and one that showed another
/// computer goes into the first window of this one's.
fn openings(saved: Vec<SavedWindow>) -> Vec<Opening> {
    let mut windows: Vec<(usize, Opening)> = Vec::new();
    let mut elsewhere: Vec<(String, Showing)> = Vec::new();
    for w in saved {
        let mut showing = Showing {
            layout: w.layout,
            device_tabs: crate::panel::device_tabs::from_session(w.devices, w.device_tabs)
                .into_iter()
                .collect(),
            thread: w.thread,
        };
        if showing.layout.is_empty() {
            showing.layout = w.panes.into_iter().map(|t| vec![t]).collect();
        }
        if showing.layout.is_empty() {
            showing
                .layout
                .extend(showing.thread.clone().map(|t| vec![t]));
        }
        if let Some(host) = w.remote {
            if !elsewhere.iter().any(|(h, _)| *h == host) {
                elsewhere.push((host, showing));
            }
            continue;
        }
        match windows.iter_mut().find(|(group, _)| *group == w.group) {
            Some((_, window)) => window.here.join(showing),
            None => windows.push((
                w.group,
                Opening {
                    here: showing,
                    others: w.others,
                    front: w.front,
                },
            )),
        }
    }
    let mut windows: Vec<Opening> = windows.into_iter().map(|(_, w)| w).collect();
    if windows.is_empty() {
        windows.push(Opening::default());
    }
    for (host, showing) in elsewhere {
        if !windows[0].others.iter().any(|(h, _)| *h == host) {
            windows[0].others.push((host, showing));
        }
    }
    windows
}

/// Remember each window's threads and panes for next time.
pub fn save_session(cx: &mut App) {
    let Some(env) = cx.try_global::<AppEnv>() else {
        return;
    };
    let mut saved = Vec::new();
    for (group, open) in env.open.iter().enumerate() {
        if !open.is_open() {
            continue;
        }
        let mut window = SavedWindow {
            group,
            front: open
                .stores
                .get(open.front)
                .and_then(WeakEntity::upgrade)
                .and_then(|s| s.read(cx).remote().map(str::to_owned)),
            ..Default::default()
        };
        for store in open.stores() {
            let store = store.read(cx);
            let showing = Showing::of(store);
            match store.remote() {
                Some(host) => window.others.push((host.to_owned(), showing)),
                None => {
                    window.thread = showing.thread;
                    window.layout = showing.layout;
                    window.device_tabs = showing.device_tabs;
                }
            }
        }
        saved.push(window);
    }
    if let Ok(json) = serde_json::to_vec_pretty(&saved) {
        crate::host::save_session(&env.paths, &json);
    }
}

/// Reopen last session's windows; a single one if none.
pub fn restore(cx: &mut App) {
    let Some(env) = cx.try_global::<AppEnv>() else {
        return;
    };
    let saved: Vec<SavedWindow> = crate::host::load_session(&env.paths)
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    let windows = openings(saved);
    let mut hosts = crate::remote::connected(cx);
    for (host, _) in windows.iter().flat_map(|w| &w.others) {
        // A window on it from before windows listed several computers.
        // (Later ones are in the list already, or were disconnected.)
        if !crate::remote::has_connected(cx) && !hosts.contains(host) {
            hosts.push(host.clone());
        }
    }
    // A dev run on another computer: `AGENTLOFT_DEV_REMOTE=<ssh host>`.
    #[cfg(not(target_arch = "wasm32"))]
    let mut windows = windows;
    #[cfg(not(target_arch = "wasm32"))]
    if let Some(host) = std::env::var("AGENTLOFT_DEV_REMOTE")
        .ok()
        .filter(|h| loft_client::valid_destination(h))
    {
        windows.truncate(1);
        windows[0].front = Some(host.clone());
        if !hosts.contains(&host) {
            hosts.push(host);
        }
    }
    hosts.retain(|h| loft_client::valid_destination(h));
    set_hosts(hosts, cx);
    for window in windows {
        open_with(window, cx);
    }
}

fn set_hosts(hosts: Vec<String>, cx: &mut App) {
    if !crate::host::IS_WEB {
        crate::remote::save_connected(&hosts, cx);
    }
    cx.global_mut::<AppEnv>().hosts = hosts;
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Placement {
    /// A separate window.
    Window,
}

/// Open a workspace window, optionally showing `thread`.
pub fn open(
    thread: Option<ThreadId>,
    placement: Placement,
    cx: &mut App,
) -> Option<AnyWindowHandle> {
    let Placement::Window = placement;
    let here = Showing {
        thread,
        ..Default::default()
    };
    open_with(
        Opening {
            here,
            ..Default::default()
        },
        cx,
    )
}

/// A store connected to this computer's daemon: an open window's, else one
/// of its own.
pub fn local_store(cx: &mut App) -> Option<Entity<AppStore>> {
    let open = stores(cx)
        .into_iter()
        .find(|s| s.read(cx).remote().is_none());
    let env = cx.try_global::<AppEnv>()?;
    if let Some(store) = open.or_else(|| env.local.clone()) {
        return Some(store);
    }
    let store = new_store(None, cx)?;
    cx.global_mut::<AppEnv>().local = Some(store.clone());
    Some(store)
}

fn new_store(remote: Option<String>, cx: &mut App) -> Option<Entity<AppStore>> {
    let env = cx.try_global::<AppEnv>()?;
    let (runtime, paths) = (env.runtime.clone(), env.paths.clone());
    let called = remote.as_deref().and_then(|h| crate::remote::called(h, cx));
    Some(cx.new(|cx| {
        let mut store = AppStore::new(runtime, paths, remote, cx);
        store.set_called(called, cx);
        store
    }))
}

/// How the connection to SSH host `host` is doing, if there is one.
pub fn connection(host: &str, cx: &App) -> Option<ConnState> {
    let store = stores(cx)
        .into_iter()
        .find(|s| s.read(cx).remote() == Some(host))?;
    Some(store.read(cx).conn.clone())
}

/// What `host` is called: the name given to it, or once connected its own.
pub fn computer_name(host: &str, cx: &App) -> Option<String> {
    crate::remote::called(host, cx).or_else(|| {
        stores(cx)
            .iter()
            .find(|s| s.read(cx).remote() == Some(host))
            .and_then(|s| s.read(cx).computer())
            // Its address isn't a name.
            .filter(|name| !host.ends_with(name.as_str()))
    })
}

/// Call `host` `name` from now on, everywhere it is shown (empty: by its own
/// name again).
pub fn rename_computer(host: &str, name: &str, cx: &mut App) {
    crate::remote::call(host, name, cx);
    let called = crate::remote::called(host, cx);
    for store in stores(cx) {
        if store.read(cx).remote() == Some(host) {
            store.update(cx, |s, cx| s.set_called(called.clone(), cx));
        }
    }
    refresh_all(cx);
    cx.defer(crate::settings::refresh);
}

/// Do `f` with every window's computers.
fn in_windows(
    cx: &mut App,
    f: impl Fn(&mut Computers, &mut Window, &mut gpui_kit::Context<Computers>),
) {
    let open = cx.global::<AppEnv>().open.clone();
    for open in open {
        let Some(computers) = open.computers else {
            continue;
        };
        let _ = open.window.update(cx, |_, window, cx| {
            let _ = computers.update(cx, |c, cx| f(c, window, cx));
        });
    }
}

/// Connect to the Agentloft of SSH host `host`: its threads are listed in
/// every window from now on (after a restart too), and the window in front
/// shows it.
pub fn connect(host: String, cx: &mut App) {
    // Not from within a window's update: it changes every window.
    cx.defer(move |cx| connect_now(host, cx));
}

fn connect_now(host: String, cx: &mut App) {
    if cx.try_global::<AppEnv>().is_none() {
        return;
    }
    crate::remote::remember(&host, cx);
    let mut hosts = cx.global::<AppEnv>().hosts.clone();
    if !hosts.contains(&host) {
        hosts.push(host.clone());
        set_hosts(hosts, cx);
        in_windows(cx, |computers, window, cx| {
            if let Some(store) = new_store(Some(host.clone()), cx) {
                computers.add(store, window, cx);
            }
        });
    }
    cx.global_mut::<AppEnv>().open.retain(Open::is_open);
    let Some(front) = front(cx) else {
        open_with(
            Opening {
                front: Some(host),
                ..Default::default()
            },
            cx,
        );
        return;
    };
    let computers = open_as(front, cx).and_then(|open| open.computers.clone());
    let _ = front.update(cx, |_, window, cx| {
        window.activate_window();
        if let Some(computers) = computers {
            let _ = computers.update(cx, |c, cx| c.show_host(&host, window, cx));
        }
    });
}

/// Disconnect from `host`: its threads leave every window (and go on there).
pub fn disconnect(host: String, cx: &mut App) {
    cx.defer(move |cx| disconnect_now(&host, cx));
}

fn disconnect_now(host: &str, cx: &mut App) {
    let Some(env) = cx.try_global::<AppEnv>() else {
        return;
    };
    let mut hosts = env.hosts.clone();
    hosts.retain(|h| h != host);
    set_hosts(hosts, cx);
    in_windows(cx, |computers, window, cx| {
        computers.remove(host, window, cx)
    });
    #[cfg(not(target_arch = "wasm32"))]
    crate::host::set_remote_client(host, None);
    crate::attention::set_waiting(Some(host), 0);
    cx.defer(crate::settings::refresh);
}

/// Open a workspace window on every computer.
fn open_with(opening: Opening, cx: &mut App) -> Option<AnyWindowHandle> {
    let Some(env) = cx.try_global::<AppEnv>() else {
        tracing::error!("windows::init was not called");
        return None;
    };
    let hosts = env.hosts.clone();
    let front = opening
        .front
        .and_then(|front| hosts.iter().position(|h| *h == front))
        .map_or(0, |at| at + 1);
    let mut stores = vec![new_store(None, cx)?];
    opening.here.restore(&stores[0], cx);
    let mut others = opening.others;
    for host in hosts {
        let store = new_store(Some(host.clone()), cx)?;
        if let Some(at) = others.iter().position(|(h, _)| *h == host) {
            others.swap_remove(at).1.restore(&store, cx);
        }
        stores.push(store);
    }
    let bounds = Bounds::centered(None, size(px(1240.), px(820.)), cx);
    let opened = gpui_kit::open_window(
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            window_min_size: Some(size(px(720.), px(480.))),
            titlebar: Some(TitlebarOptions {
                title: Some("Agentloft".into()),
                appears_transparent: true,
                traffic_light_position: Some(point(px(16.), px(18.))),
            }),
            ..Default::default()
        },
        cx,
        move |window, cx| cx.new(|cx| Computers::new(stores, front, window, cx)),
    );
    match opened {
        Ok((handle, computers)) => {
            let env = cx.global_mut::<AppEnv>();
            if let Some(open) = env.open.iter_mut().find(|open| open.window == handle) {
                open.computers = Some(computers.downgrade());
            }
            Some(handle)
        }
        Err(err) => {
            tracing::error!("open window: {err:#}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(id: &str) -> ThreadId {
        ThreadId(id.into())
    }

    #[test]
    fn a_window_on_another_computer_joins_the_first_one() {
        // As saved before windows listed several computers.
        let saved = serde_json::from_str(
            r#"[
                {"thread": "far", "group": 0, "layout": [["far"], ["wide"]], "remote": "me@mini"},
                {"thread": "a", "group": 1, "layout": [["a"], ["b"]]}
            ]"#,
        )
        .unwrap();
        let windows = openings(saved);
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].here.thread, Some(id("a")));
        assert_eq!(windows[0].here.layout, [[id("a")], [id("b")]]);
        assert_eq!(windows[0].front, None);
        let (host, showing) = &windows[0].others[0];
        assert_eq!(host, "me@mini");
        assert_eq!(showing.layout, [[id("far")], [id("wide")]]);
    }

    #[test]
    fn only_a_window_elsewhere_still_opens_one_here() {
        let saved = serde_json::from_str(r#"[{"thread": "far", "remote": "me@mini"}]"#).unwrap();
        let windows = openings(saved);
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].here, Showing::default());
        assert_eq!(windows[0].others[0].1.layout, [[id("far")]]);
        assert_eq!(openings(Vec::new()), [Opening::default()]);
    }

    #[test]
    fn what_each_computer_showed_comes_back() {
        let saved = SavedWindow {
            thread: Some(id("a")),
            layout: vec![vec![id("a")]],
            others: vec![(
                "mini".into(),
                Showing {
                    thread: Some(id("far")),
                    layout: vec![vec![id("far")]],
                    device_tabs: Vec::new(),
                },
            )],
            front: Some("mini".into()),
            ..Default::default()
        };
        let json = serde_json::to_vec(&[saved]).unwrap();
        let windows = openings(serde_json::from_slice(&json).unwrap());
        assert_eq!(windows[0].front.as_deref(), Some("mini"));
        assert_eq!(windows[0].others[0].1.thread, Some(id("far")));
    }

    #[test]
    fn tabs_of_one_group_become_panes_of_one_window() {
        let saved = serde_json::from_str(
            r#"[{"thread": "a", "group": 3}, {"thread": "b", "group": 3, "panes": ["a", "b"]}]"#,
        )
        .unwrap();
        let windows = openings(saved);
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].here.layout, [[id("a")], [id("b")]]);
    }
}

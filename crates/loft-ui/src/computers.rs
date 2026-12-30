//! One window, several computers: this one's Agentloft and those of the SSH
//! hosts connected to (ADR-0012 §"Computers in one window").
//!
//! Each computer has a store (its daemon connection) and a workspace view of
//! its own, so nothing in a view has to ask which daemon a thread is on. The
//! window draws one of the views, the one in front. Every view's sidebar
//! lists the threads of all of them, and picking one brings its computer to
//! the front (`StoreEvent::Front`); what the sidebar looked like goes along,
//! so only the conversation seems to change.

use crate::press::ClaimsPress as _;
use crate::store::{AppStore, ConnState, StoreEvent};
use crate::theme::Palette;
use crate::workspace::WorkspaceView;
use gpui_kit::assets::IconName;
use gpui_kit::component::{Icon, Sizable as _, h_flex};
use gpui_kit::{
    App, AppContext as _, Context, Div, Entity, FontWeight, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, StatefulInteractiveElement as _, Styled as _, Subscription, Window,
    div, prelude::FluentBuilder as _, px,
};

/// What a workspace window holds.
pub struct Computers {
    all: Vec<Computer>,
    /// The one shown, by its place in `all`.
    front: usize,
    _activation: Subscription,
}

struct Computer {
    store: Entity<AppStore>,
    view: Entity<WorkspaceView>,
    /// As last seen, to tell the settings window when it changes.
    conn: ConnState,
    _subs: [Subscription; 2],
}

impl Computers {
    /// A window on `stores`, the one at `front` shown.
    pub fn new(
        stores: Vec<Entity<AppStore>>,
        front: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let activation = cx.observe_window_activation(window, |this, window, cx| {
            // Back at the computer: one that was asleep or out of reach may
            // not be any more.
            if window.is_window_active() {
                for computer in &this.all {
                    computer.store.update(cx, |s, cx| {
                        if s.remote().is_some() {
                            s.retry_now(cx)
                        }
                    });
                }
            }
        });
        let mut this = Self {
            all: Vec::new(),
            front,
            _activation: activation,
        };
        for (ix, store) in stores.into_iter().enumerate() {
            store.update(cx, |s, cx| s.set_in_front(ix == front, cx));
            this.push(store, window, cx);
        }
        this.note(window, cx);
        this
    }

    fn push(&mut self, store: Entity<AppStore>, window: &mut Window, cx: &mut Context<Self>) {
        let view = cx.new(|cx| WorkspaceView::new(store.clone(), window, cx));
        let subs = [
            cx.subscribe_in(&store, window, |this, store, event, window, cx| {
                if matches!(event, StoreEvent::Front) {
                    this.show(store, window, cx);
                }
            }),
            cx.observe(&store, |this, store, cx| {
                // The view in front lists this computer's threads too.
                if let Some(front) = this.all.get(this.front) {
                    front.view.update(cx, |_, cx| cx.notify());
                }
                let conn = store.read(cx).conn.clone();
                if let Some(computer) = this.all.iter_mut().find(|c| c.store == store)
                    && computer.conn != conn
                {
                    computer.conn = conn;
                    // Settings ▸ Other computers says how each is doing.
                    cx.defer(crate::settings::refresh);
                }
            }),
        ];
        self.all.push(Computer {
            conn: store.read(cx).conn.clone(),
            store,
            view,
            _subs: subs,
        });
    }

    /// Tell the app which stores this window has, and which is in front.
    fn note(&self, window: &Window, cx: &mut Context<Self>) {
        crate::windows::note_stores(
            window.window_handle(),
            self.all.iter().map(|c| c.store.downgrade()).collect(),
            self.front,
            cx,
        );
    }

    fn at(&self, host: &str, cx: &gpui_kit::App) -> Option<usize> {
        self.all
            .iter()
            .position(|c| c.store.read(cx).remote() == Some(host))
    }

    /// List `store`'s computer in this window too.
    pub fn add(&mut self, store: Entity<AppStore>, window: &mut Window, cx: &mut Context<Self>) {
        store.update(cx, |s, cx| s.set_in_front(false, cx));
        self.push(store, window, cx);
        self.note(window, cx);
        cx.notify();
    }

    /// Let go of `host`: its connection ends with its store.
    pub fn remove(&mut self, host: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(at) = self.at(host, cx) else {
            return;
        };
        if at == self.front {
            let next = usize::from(at == 0);
            let Some(next) = self.all.get(next).map(|c| c.store.clone()) else {
                return;
            };
            self.show(&next, window, cx);
        }
        self.all.remove(at);
        if self.front > at {
            self.front -= 1;
        }
        self.note(window, cx);
        cx.notify();
    }

    pub fn show_host(&mut self, host: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(store) = self.at(host, cx).map(|at| self.all[at].store.clone()) {
            self.show(&store, window, cx);
        }
    }

    /// Bring `store`'s computer to the front.
    fn show(&mut self, store: &Entity<AppStore>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(to) = self.all.iter().position(|c| &c.store == store) else {
            return;
        };
        if to == self.front {
            return;
        }
        let from = std::mem::replace(&mut self.front, to);
        self.all[from]
            .store
            .update(cx, |s, cx| s.set_in_front(false, cx));
        store.update(cx, |s, cx| s.set_in_front(true, cx));
        self.note(window, cx);
        let look = self.all[from]
            .view
            .update(cx, |view, cx| view.leave_front(cx));
        self.all[to]
            .view
            .update(cx, |view, cx| view.come_to_front(look, window, cx));
        cx.notify();
    }
}

/// A row of the computers in `stores`, `shown` picked; a click on another
/// calls `pick` with its place among them.
pub(crate) fn tabs(
    id: &'static str,
    stores: &[Entity<AppStore>],
    shown: &Entity<AppStore>,
    p: &Palette,
    cx: &App,
    pick: impl Fn(usize, &mut Window, &mut App) + 'static,
) -> Div {
    let pick = std::rc::Rc::new(pick);
    let mut tabs = h_flex()
        .min_w_0()
        .flex_wrap()
        .p(px(2.))
        .gap(px(2.))
        .rounded(px(8.))
        .bg(p.muted);
    for (ix, store) in stores.iter().enumerate() {
        let active = store == shown;
        let store = store.read(cx);
        let (icon, name) = match store.computer() {
            None => (IconName::Laptop, "This computer".to_owned()),
            Some(name) if matches!(store.conn, ConnState::Disconnected(_)) => {
                (IconName::ServerOff, name)
            }
            Some(name) => (IconName::Server, name),
        };
        let pick = pick.clone();
        tabs = tabs.child(
            h_flex()
                .id((id, ix))
                .gap_1p5()
                .items_center()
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
                .when(!active, |d| {
                    d.text_color(p.muted_foreground)
                        .hover(|d| d.text_color(p.foreground))
                })
                .child(Icon::new(icon).xsmall())
                .child(div().max_w(px(200.)).truncate().child(name))
                .claims_press()
                .on_click(move |_, window, cx| {
                    if !active {
                        pick(ix, window, cx)
                    }
                }),
        );
    }
    tabs
}

impl Render for Computers {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div().size_full().child(self.all[self.front].view.clone())
    }
}

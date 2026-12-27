//! GPUI-free client for `agentloftd` (ADR-0010): issues requests, manages
//! subscriptions, and — on native targets — connects over the local socket
//! and can start the daemon. [`model`] holds mirrored projections that apply
//! snapshots, events, deltas.
//!
//! Two transports carry the same `ClientMsg` / `ServerMsg` JSON:
//! - native: length-prefixed frames on the daemon's Unix socket ([`native`]);
//! - wasm: one message per WebSocket message to the daemon's web listener
//!   ([`web`], ADR-0016).

pub mod model;

#[cfg(not(target_arch = "wasm32"))]
pub mod local;
#[cfg(not(target_arch = "wasm32"))]
mod native;
#[cfg(not(target_arch = "wasm32"))]
pub use native::{connect_or_spawn, daemon_binary};
#[cfg(not(target_arch = "wasm32"))]
pub mod ssh;
#[cfg(not(target_arch = "wasm32"))]
pub mod update;

/// Whether `destination` can be handed to `ssh` as a host: an alias from
/// `~/.ssh/config`, `host`, `user@host`, `host:port` is not one (use an
/// alias or `ssh://user@host:port`). Never an option (`-…`).
pub fn valid_destination(destination: &str) -> bool {
    !destination.is_empty()
        && destination.len() <= 255
        && !destination.starts_with('-')
        && destination
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "@._-:/[]%+".contains(c))
}

#[cfg(target_arch = "wasm32")]
pub mod web;

use loft_protocol::{
    ClientMsg, Delta, ErrorBody, ErrorCode, EventEnvelope, Request, Response, ServerMsg, Snapshot,
    Topic, Welcome,
};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::{mpsc, oneshot};

#[derive(Debug, Clone)]
pub enum ClientEvent {
    Snapshot {
        sub_id: u64,
        snapshot: Snapshot,
    },
    Event {
        sub_id: u64,
        event: EventEnvelope,
    },
    Delta {
        sub_id: u64,
        delta: Delta,
    },
    TerminalOutput {
        sub_id: u64,
        id: loft_protocol::TerminalId,
        data: Vec<u8>,
    },
    TerminalExited {
        sub_id: u64,
        id: loft_protocol::TerminalId,
        code: Option<i32>,
    },
    /// A new picture of a page of the daemon's browser (acknowledge it
    /// with [`Client::ack_page_frame`] once shown).
    PageFrame {
        sub_id: u64,
        id: loft_protocol::PageId,
        seq: u64,
        jpeg: Vec<u8>,
    },
    PageState {
        sub_id: u64,
        page: loft_protocol::PageInfo,
    },
    PageClosed {
        sub_id: u64,
        id: loft_protocol::PageId,
        reason: String,
    },
    /// A view asked for something on this viewer's click.
    PageAction {
        sub_id: u64,
        id: loft_protocol::PageId,
        action: loft_protocol::PageAction,
    },
    /// An agent is using the page of a thread this client has open
    /// (`ServerMsg::PageDriven`).
    PageDriven {
        thread_id: loft_protocol::ThreadId,
        page: loft_protocol::PageInfo,
    },
    /// A new picture of a device's screen (`ServerMsg::DeviceFrame`):
    /// acknowledge `seq` with `Client::page_frame_ack`.
    DeviceFrame {
        sub_id: u64,
        id: loft_protocol::DeviceId,
        seq: u64,
        jpeg: Vec<u8>,
        /// A foldable's picture: of its cover (else its main screen).
        on_cover: Option<bool>,
    },
    DeviceState {
        sub_id: u64,
        device: loft_protocol::DeviceInfo,
    },
    DeviceList {
        sub_id: u64,
        devices: Vec<loft_protocol::DeviceInfo>,
        support: loft_protocol::DeviceSupport,
    },
    /// An agent is using a device for a thread (`ServerMsg::DeviceDriven`).
    DeviceDriven {
        thread_id: loft_protocol::ThreadId,
        device: loft_protocol::DeviceInfo,
    },
    /// A thread's browser tabs changed (`ServerMsg::PageTabs`).
    PageTabs {
        thread_id: loft_protocol::ThreadId,
        pages: Vec<loft_protocol::PageInfo>,
    },
    /// Connection-level error from the daemon.
    Fatal(ErrorBody),
    Disconnected,
}

pub(crate) type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Response, ErrorBody>>>>>;

struct Inner {
    tx: mpsc::UnboundedSender<ClientMsg>,
    pending: Pending,
    next_id: AtomicU64,
    welcome: Welcome,
}

/// Cheap to clone; all clones share one connection.
#[derive(Clone)]
pub struct Client {
    inner: Arc<Inner>,
}

/// Route one message from the daemon: answers go to their waiting request,
/// everything else becomes a [`ClientEvent`]. Returns `false` once nobody
/// is listening for events any more.
pub(crate) fn dispatch(
    msg: ServerMsg,
    pending: &Pending,
    events: &mpsc::UnboundedSender<ClientEvent>,
) -> bool {
    let event = match msg {
        ServerMsg::Response { id, result } => {
            let waiter = pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
            if let Some(waiter) = waiter {
                let _ = waiter.send(result);
            }
            return true;
        }
        ServerMsg::Snapshot { sub_id, snapshot } => ClientEvent::Snapshot { sub_id, snapshot },
        ServerMsg::Event { sub_id, event } => ClientEvent::Event { sub_id, event },
        ServerMsg::Delta { sub_id, delta } => ClientEvent::Delta { sub_id, delta },
        ServerMsg::TerminalOutput { sub_id, id, data } => ClientEvent::TerminalOutput {
            sub_id,
            id,
            data: data.0,
        },
        ServerMsg::TerminalExited { sub_id, id, code } => {
            ClientEvent::TerminalExited { sub_id, id, code }
        }
        ServerMsg::PageFrame { sub_id, id, frame } => ClientEvent::PageFrame {
            sub_id,
            id,
            seq: frame.seq,
            jpeg: frame.jpeg.0,
        },
        ServerMsg::PageState { sub_id, page } => ClientEvent::PageState { sub_id, page },
        ServerMsg::PageClosed { sub_id, id, reason } => {
            ClientEvent::PageClosed { sub_id, id, reason }
        }
        ServerMsg::PageAction { sub_id, id, action } => {
            ClientEvent::PageAction { sub_id, id, action }
        }
        ServerMsg::PageDriven { thread_id, page } => ClientEvent::PageDriven { thread_id, page },
        ServerMsg::PageTabs { thread_id, pages } => ClientEvent::PageTabs { thread_id, pages },
        ServerMsg::DeviceFrame { sub_id, id, frame } => ClientEvent::DeviceFrame {
            sub_id,
            id,
            seq: frame.seq,
            jpeg: frame.jpeg.0,
            on_cover: frame.on_cover,
        },
        ServerMsg::DeviceState { sub_id, device } => ClientEvent::DeviceState { sub_id, device },
        ServerMsg::DeviceList {
            sub_id,
            devices,
            support,
        } => ClientEvent::DeviceList {
            sub_id,
            devices,
            support,
        },
        ServerMsg::DeviceDriven { thread_id, device } => {
            ClientEvent::DeviceDriven { thread_id, device }
        }
        ServerMsg::Fatal(e) => ClientEvent::Fatal(e),
        ServerMsg::Welcome(_) => return true,
    };
    events.send(event).is_ok()
}

/// Answer request `id` with `err` without the daemon (it never went out).
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn fail(pending: &Pending, id: u64, err: ErrorBody) {
    let waiter = pending
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&id);
    if let Some(waiter) = waiter {
        let _ = waiter.send(Err(err));
    }
}

/// The connection is gone: fail what was waiting and say so.
pub(crate) fn disconnect(pending: &Pending, events: &mpsc::UnboundedSender<ClientEvent>) {
    for (_, waiter) in pending.lock().unwrap_or_else(|e| e.into_inner()).drain() {
        let _ = waiter.send(Err(disconnected()));
    }
    let _ = events.send(ClientEvent::Disconnected);
}

impl Client {
    pub(crate) fn new(
        tx: mpsc::UnboundedSender<ClientMsg>,
        pending: Pending,
        welcome: Welcome,
    ) -> Self {
        Client {
            inner: Arc::new(Inner {
                tx,
                pending,
                next_id: AtomicU64::new(1),
                welcome,
            }),
        }
    }

    pub fn welcome(&self) -> &Welcome {
        &self.inner.welcome
    }

    /// Send a request; the returned future works on any executor.
    pub fn request(
        &self,
        body: Request,
    ) -> impl Future<Output = Result<Response, ErrorBody>> + Send + 'static {
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.inner
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, tx);
        let sent = self.inner.tx.send(ClientMsg::Request { id, body }).is_ok();
        async move {
            if !sent {
                return Err(disconnected());
            }
            rx.await.unwrap_or_else(|_| Err(disconnected()))
        }
    }

    /// Subscribe to a topic; returns the subscription id.
    pub fn subscribe(&self, topic: Topic) -> u64 {
        let sub_id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let _ = self.inner.tx.send(ClientMsg::Subscribe { sub_id, topic });
        sub_id
    }

    /// This viewer has shown picture `seq` of the page it watches on
    /// `sub_id`, and can take the next.
    pub fn ack_page_frame(&self, sub_id: u64, seq: u64) {
        let _ = self.inner.tx.send(ClientMsg::PageFrameAck { sub_id, seq });
    }

    pub fn unsubscribe(&self, sub_id: u64) {
        let _ = self.inner.tx.send(ClientMsg::Unsubscribe { sub_id });
    }
}

pub(crate) fn disconnected() -> ErrorBody {
    ErrorBody::new(ErrorCode::Internal, "disconnected from agentloftd")
}

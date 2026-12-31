//! UI-side state: the daemon connection, the mirrored workspace, and one
//! [`ThreadState`] entity per open thread (ADR-0010: client I/O on tokio,
//! state applied on the GPUI main thread).

use crate::panel::terminal::TerminalPane;
use gpui_kit::component::message_scroller::MessageScrollerState;
use gpui_kit::component::text::TextViewState;
use gpui_kit::{App, AppContext as _, AsyncApp, Context, Entity, WeakEntity};
use loft_client::model::{ThreadModel, WorkspaceModel};
use loft_client::{Client, ClientEvent};
use loft_config::Paths;
use loft_protocol::{
    Attachment, DecisionKind, Delta, ErrorBody, Event, HarnessId, ItemBody, ItemId, ItemStatus,
    ProjectId, Request, RequestId, Response, Snapshot, TerminalId, ThreadId, ThreadStatus, Topic,
};
use std::collections::{HashMap, HashSet};
use std::time::Duration;
use tokio::sync::mpsc::UnboundedReceiver;

pub const BUILD: &str = env!("CARGO_PKG_VERSION");

/// A message on its way out of the composer: what was typed, and the
/// images with it.
#[derive(Clone)]
pub struct Outgoing {
    pub text: String,
    pub images: Vec<crate::attachments::PendingImage>,
}

impl Outgoing {
    pub fn new(text: String, images: Vec<crate::attachments::PendingImage>) -> Self {
        Self { text, images }
    }

    fn attachments(&self) -> Vec<Attachment> {
        self.images.iter().map(|i| i.to_attachment()).collect()
    }
}

/// Something the user said (as opposed to the agent's work).
fn is_said(item: &loft_protocol::Item) -> bool {
    matches!(item.body, ItemBody::UserMessage { .. })
}

/// What of a turn's `work` stays in view while it is folded under "Worked
/// for …": what the user said along the way (a steer is part of the
/// conversation, not of the agent's work), agents still at work, and views
/// the agent drew (they are part of its answer, not a step towards it).
fn shown_when_folded(
    items: &[loft_protocol::Item],
    work: &[usize],
    still_running: impl Fn(usize) -> bool,
) -> Vec<usize> {
    work.iter()
        .copied()
        .filter(|&i| is_said(&items[i]) || crate::view::is_view(&items[i]) || still_running(i))
        .collect()
}

/// Whether item `ix` is something the user said into a turn already under
/// way (a steer), not the message that started it.
pub fn is_steer(items: &[loft_protocol::Item], ix: usize) -> bool {
    let Some(item) = items.get(ix).filter(|item| is_said(item)) else {
        return false;
    };
    let Some(turn) = &item.turn_id else {
        return false;
    };
    items[..ix]
        .iter()
        .rev()
        .take_while(|earlier| earlier.turn_id.as_ref() == Some(turn))
        .any(|earlier| earlier.parent_id.is_none() && !is_said(earlier))
}

#[cfg(test)]
mod steer_tests {
    use super::*;
    use loft_protocol::{Item, ItemStatus, TurnId};

    fn item(turn: &TurnId, body: ItemBody) -> Item {
        Item {
            id: ItemId::new(),
            thread_id: ThreadId::new(),
            turn_id: Some(turn.clone()),
            ordinal: 0,
            status: ItemStatus::Completed,
            body,
            updated_at_ms: 0,
            parent_id: None,
            started_at_ms: None,
        }
    }

    fn said(turn: &TurnId, text: &str) -> Item {
        item(
            turn,
            ItemBody::UserMessage {
                text: text.into(),
                attachments: Vec::new(),
            },
        )
    }

    fn note(turn: &TurnId, text: &str) -> Item {
        item(turn, ItemBody::AssistantMessage { text: text.into() })
    }

    #[test]
    fn a_steer_stays_in_view_when_the_work_is_folded() {
        let (first, second) = (TurnId::new(), TurnId::new());
        let items = vec![
            said(&first, "do some work"),
            note(&first, "looking"),
            said(&first, "stop"),
            note(&first, "one more thing"),
            note(&first, "Stopped."),
            said(&second, "thanks"),
        ];
        // The prompt opens its turn; what is said into it later steers it.
        assert!(!is_steer(&items, 0));
        assert!(is_steer(&items, 2));
        assert!(!is_steer(&items, 1), "not something the user said");
        assert!(!is_steer(&items, 5), "the next turn's own prompt");
        assert!(!is_steer(&items, 99));

        // Folded, the steer shows and the agent's steps don't.
        let work = [1, 2, 3];
        assert_eq!(shown_when_folded(&items, &work, |_| false), [2]);
        // An agent still running stays too, in order.
        assert_eq!(shown_when_folded(&items, &work, |i| i == 3), [2, 3]);
        assert!(shown_when_folded(&items, &[1, 3], |_| false).is_empty());
    }

    #[test]
    fn two_messages_sent_together_are_both_the_prompt() {
        let turn = TurnId::new();
        let items = vec![
            said(&turn, "first"),
            said(&turn, "and this"),
            note(&turn, "ok"),
        ];
        assert!(!is_steer(&items, 0) && !is_steer(&items, 1));
    }

    fn thought(turn: &TurnId, text: &str, status: ItemStatus) -> Item {
        let mut it = item(turn, ItemBody::Reasoning { text: text.into() });
        it.status = status;
        it
    }

    fn tool(turn: &TurnId, kind: loft_protocol::ToolKind, status: ItemStatus) -> Item {
        let mut it = item(
            turn,
            ItemBody::ToolCall {
                tool: "Shell".into(),
                tool_kind: kind,
                title: "Shell".into(),
                input: serde_json::Value::Null,
                output: None,
                is_error: false,
                images: Vec::new(),
            },
        );
        it.status = status;
        it
    }

    #[test]
    fn rolling_window_pairs_steps_and_folds_older_work() {
        use loft_protocol::ToolKind;
        let turn = TurnId::new();
        // 6 paired steps: 5 completed (thought + tool) + 1 active thought.
        let mut items = Vec::new();
        for i in 0..5 {
            items.push(thought(&turn, &format!("Step {i}"), ItemStatus::Completed));
            items.push(tool(&turn, ToolKind::FileRead, ItemStatus::Completed));
        }
        items.push(thought(&turn, "Step 5", ItemStatus::InProgress));
        let work: Vec<usize> = (0..items.len()).collect();

        let units = build_work_units(&items, &work);
        assert_eq!(units.len(), 6);
        let stats = work_stats(&items, &work, &units);
        assert_eq!(stats.steps, 6);
        assert_eq!(stats.reads, 5);
        assert_eq!(stats.label().as_deref(), Some("6 steps · 5 reads"));

        let mut rows = Vec::new();
        let mut expanded = HashMap::new();
        push_work_rows(
            &mut rows,
            &items,
            &turn,
            units,
            true,
            false,
            &expanded,
            |_| false,
        );
        // 3 earlier steps folded into 1 WorkRollup + 3 recent WorkSteps.
        assert_eq!(rows.len(), 4);
        let rollup_key = match &rows[0] {
            Row::WorkRollup {
                key,
                steps,
                tools,
                expanded: exp,
            } => {
                assert_eq!(*steps, 3);
                assert_eq!(tools.len(), 3);
                assert!(!exp);
                key.clone()
            }
            other => panic!("expected WorkRollup, got {other:?}"),
        };
        assert!(matches!(
            rows[1],
            Row::WorkStep {
                reasoning: Some(6),
                active: false,
                first: true,
                last: false,
                ..
            }
        ));
        assert!(matches!(
            rows[2],
            Row::WorkStep {
                reasoning: Some(8),
                active: false,
                first: false,
                last: false,
                ..
            }
        ));
        assert!(matches!(
            rows[3],
            Row::WorkStep {
                reasoning: Some(10),
                active: true,
                first: false,
                last: true,
                ..
            }
        ));

        // Expanding the rollup puts all 6 steps on one continuous rail.
        expanded.insert(rollup_key, true);
        let mut open_rows = Vec::new();
        let units = build_work_units(&items, &work);
        push_work_rows(
            &mut open_rows,
            &items,
            &turn,
            units,
            true,
            false,
            &expanded,
            |_| false,
        );
        assert_eq!(open_rows.len(), 7);
        assert!(matches!(
            open_rows[0],
            Row::WorkRollup { expanded: true, .. }
        ));
        assert!(matches!(
            open_rows[1],
            Row::WorkStep {
                first: true,
                last: false,
                ..
            }
        ));
        assert!(matches!(
            open_rows[4],
            Row::WorkStep {
                first: false,
                last: false,
                ..
            }
        ));
        assert!(matches!(
            open_rows[6],
            Row::WorkStep {
                active: true,
                first: false,
                last: true,
                ..
            }
        ));
    }

    #[test]
    fn rolling_window_never_hides_steers_or_open_approvals() {
        use loft_protocol::ToolKind;
        let turn = TurnId::new();
        // [S0, S1, Steer, S2(approval), S3, S4, S5(live)]
        let items = vec![
            thought(&turn, "s0", ItemStatus::Completed),
            tool(&turn, ToolKind::Command, ItemStatus::Completed),
            thought(&turn, "s1", ItemStatus::Completed),
            said(&turn, "check this too"),
            thought(&turn, "s2", ItemStatus::Completed),
            tool(&turn, ToolKind::Command, ItemStatus::Completed), // index 5: open approval
            thought(&turn, "s3", ItemStatus::Completed),
            thought(&turn, "s4", ItemStatus::Completed),
            thought(&turn, "s5", ItemStatus::InProgress),
        ];
        let work: Vec<usize> = (0..items.len()).collect();
        let units = build_work_units(&items, &work);
        let mut rows = Vec::new();
        push_work_rows(
            &mut rows,
            &items,
            &turn,
            units,
            true,
            false,
            &HashMap::new(),
            |i| i == 5,
        );
        // S0+S1 roll up, Steer stays in place, S2 stays visible (open approval), then S3..S5.
        assert!(matches!(rows[0], Row::WorkRollup { steps: 2, .. }));
        assert!(matches!(rows[1], Row::Item(3)));
        assert!(matches!(
            rows[2],
            Row::WorkStep {
                reasoning: Some(4),
                first: true,
                last: false,
                ..
            }
        ));
        assert_eq!(rows.len(), 6);
    }

    #[test]
    fn finished_turn_does_not_add_rollup_when_opened() {
        let turn = TurnId::new();
        let items: Vec<Item> = (0..6)
            .map(|i| thought(&turn, &format!("s{i}"), ItemStatus::Completed))
            .collect();
        let work: Vec<usize> = (0..items.len()).collect();
        let units = build_work_units(&items, &work);
        let mut rows = Vec::new();
        push_work_rows(
            &mut rows,
            &items,
            &turn,
            units,
            false,
            false,
            &HashMap::new(),
            |_| false,
        );
        assert_eq!(rows.len(), 6);
        assert!(
            rows.iter()
                .all(|r| matches!(r, Row::WorkStep { active: false, .. }))
        );
    }

    #[test]
    fn live_work_updates_append_instead_of_splicing_earlier_rows() {
        let old = vec![
            Row::Item(0),
            Row::Work {
                turn_ix: 1,
                open: true,
                stats: WorkStats {
                    steps: 1,
                    reads: 1,
                    ..Default::default()
                },
            },
            Row::WorkStep {
                reasoning: Some(1),
                tools: vec![2],
                active: true,
                first: true,
                last: true,
            },
        ];
        let new = vec![
            Row::Item(0),
            Row::Work {
                turn_ix: 1,
                open: true,
                stats: WorkStats {
                    steps: 2,
                    reads: 1,
                    commands: 1,
                    ..Default::default()
                },
            },
            Row::WorkStep {
                reasoning: Some(1),
                tools: vec![2],
                active: false,
                first: true,
                last: false,
            },
            Row::WorkStep {
                reasoning: Some(3),
                tools: vec![4],
                active: true,
                first: false,
                last: true,
            },
        ];
        let plan = plan_row_sync(&old, &new, false, 2, Some(3), || None);
        assert_eq!(plan.splices, vec![(3..3, 1)]);
        assert_eq!(plan.remeasure, vec![1, 2]);
        assert_eq!(plan.restore_row, None);
    }

    #[test]
    fn rolling_window_shift_preserves_scrolled_up_step() {
        let key = ItemId("rollup:t1:1".into());
        let old = vec![
            Row::Item(0),
            Row::Work {
                turn_ix: 1,
                open: true,
                stats: WorkStats {
                    steps: 5,
                    ..Default::default()
                },
            },
            Row::WorkRollup {
                key: key.clone(),
                steps: 2,
                tools: vec![],
                expanded: false,
            },
            Row::WorkStep {
                reasoning: Some(3),
                tools: vec![],
                active: false,
                first: true,
                last: false,
            },
            Row::WorkStep {
                reasoning: Some(4),
                tools: vec![],
                active: false,
                first: false,
                last: false,
            },
            Row::WorkStep {
                reasoning: Some(5),
                tools: vec![],
                active: true,
                first: false,
                last: true,
            },
        ];
        // Step 3 rolls into the rollup and step 6 arrives; reader was on step 4 (row 4).
        let new = vec![
            Row::Item(0),
            Row::Work {
                turn_ix: 1,
                open: true,
                stats: WorkStats {
                    steps: 6,
                    ..Default::default()
                },
            },
            Row::WorkRollup {
                key,
                steps: 3,
                tools: vec![],
                expanded: false,
            },
            Row::WorkStep {
                reasoning: Some(4),
                tools: vec![],
                active: false,
                first: true,
                last: false,
            },
            Row::WorkStep {
                reasoning: Some(5),
                tools: vec![],
                active: false,
                first: false,
                last: false,
            },
            Row::WorkStep {
                reasoning: Some(6),
                tools: vec![],
                active: true,
                first: false,
                last: true,
            },
        ];
        let plan = plan_row_sync(&old, &new, false, 4, None, || None);
        assert_eq!(plan.restore_row, None);
        // Through the real list: still on step 4, and as far into it.
        use gpui_kit::{ListAlignment, ListOffset, ListState, px};
        let list = ListState::new(old.len(), ListAlignment::Top, px(0.));
        list.scroll_to(ListOffset {
            item_ix: 4,
            offset_in_item: px(120.),
        });
        for (range, count) in plan.splices {
            list.splice(range, count);
        }
        assert_eq!(list.item_count(), new.len());
        let top = list.logical_scroll_top();
        assert_eq!((top.item_ix, top.offset_in_item), (3, px(120.)));
    }

    #[test]
    fn removing_trailing_rows_while_scrolled_up_never_leaves_anchor_past_end() {
        let old = vec![Row::Item(0), Row::Item(1), Row::Pending];
        let new = vec![Row::Item(0), Row::Item(1)];
        let plan = plan_row_sync(&old, &new, false, 2, None, || None);
        assert_eq!(plan.splices, vec![(2..3, 0)]);
        assert_eq!(plan.restore_row, Some(1));
    }
}

/// App-wide UI events (e.g. a timeline row asking the panel to open a file).
#[derive(Debug, Clone)]
pub enum StoreEvent {
    OpenFile {
        thread_id: ThreadId,
        rel_path: String,
    },
    OpenAgent {
        thread_id: ThreadId,
        item_id: ItemId,
    },
    /// Show what one turn changed in the Changes panel (at `path`, if set).
    OpenTurnDiff {
        thread_id: ThreadId,
        turn_id: loft_protocol::TurnId,
        path: Option<String>,
    },
    /// Show `url` in the side-panel browser.
    Browse { url: String },
    /// An agent is using one of `thread_id`'s browser tabs.
    PageDriven {
        thread_id: ThreadId,
        page: Box<loft_protocol::PageInfo>,
    },
    /// An agent is using a simulator or emulator for `thread_id`.
    DeviceDriven {
        thread_id: ThreadId,
        device: Box<loft_protocol::DeviceInfo>,
    },
    /// `thread_id`'s browser tabs are these now (oldest first).
    PageTabs {
        thread_id: ThreadId,
        pages: Vec<loft_protocol::PageInfo>,
    },
    /// A transient message for the user (toast).
    Notify { message: String, error: bool },
    /// A newer release of an agent's CLI is out (shown once per release).
    AgentUpdate {
        harness: HarnessId,
        version: String,
        /// Agentloft can install it (`UpdateHarness`).
        can_update: bool,
    },
    /// Show (`Some`) or take down (`None`) the "working on it" toast of a
    /// slow action, so its result doesn't sit beside a stale progress note.
    Progress { message: Option<String> },
    /// A newly opened thread is ready for the user's next message.
    FocusComposer { thread_id: ThreadId },
    /// Archiving needs confirmation (e.g. the worktree is dirty).
    ConfirmArchive { thread_id: ThreadId, reason: String },
    /// Put queued message `id` back in the composer to edit it.
    EditQueued { thread_id: ThreadId, id: u64 },
    /// A message couldn't be handed to the daemon: it is back in
    /// `AppStore::unsent` for the composer to take.
    Unsent { thread_id: ThreadId },
    /// Slash commands for an agent or thread arrived (refresh open `/` menu).
    CommandsUpdated,
    /// Open a terminal and run a command (e.g. 1-click agent CLI login).
    RunCommand(String),
    /// The person picked something of this computer's: its window shows it
    /// instead of another computer's (`computers.rs`).
    Front,
}

impl gpui_kit::EventEmitter<StoreEvent> for AppStore {}

/// Issue a daemon request from any view entity and handle the result there.
pub fn request_in<T: 'static>(
    store: &Entity<AppStore>,
    body: Request,
    cx: &mut Context<T>,
    then: impl FnOnce(&mut T, Result<Response, ErrorBody>, &mut Context<T>) + 'static,
) {
    let fut: std::pin::Pin<Box<dyn Future<Output = Result<Response, ErrorBody>>>> =
        match store.read(cx).client.clone() {
            Some(client) => Box::pin(client.request(body)),
            None => Box::pin(async {
                Err(ErrorBody::new(
                    loft_protocol::ErrorCode::Internal,
                    "not connected to agentloftd",
                ))
            }),
        };
    cx.spawn(async move |this: WeakEntity<T>, cx: &mut AsyncApp| {
        let result = fut.await;
        let _ = this.update(cx, |this, cx| then(this, result, cx));
    })
    .detach();
}

#[derive(Debug, Clone, PartialEq)]
pub enum ConnState {
    Connecting,
    Connected,
    Disconnected(String),
}

pub struct AppStore {
    runtime: crate::host::Runtime,
    paths: Paths,
    /// The SSH host whose Agentloft this is; `None` for this computer's own.
    remote: Option<String>,
    /// The chats folder, and where it really is (see [`Self::is_chats`]).
    chats_canonical: std::cell::RefCell<Option<(std::path::PathBuf, std::path::PathBuf)>>,
    /// The name the person gave that computer (`remote::called`).
    called: Option<String>,
    /// Its window shows this computer now, rather than another of the
    /// window's computers (`computers.rs`).
    in_front: bool,
    /// Connection attempts that failed in a row (the wait before the next
    /// grows with them).
    failures: u32,
    /// Counts the attempts to connect: a retry that was waiting is off once
    /// another attempt has begun, so they never pile up.
    attempt: u64,
    /// On an SSH host: where Agentloft keeps its data there, the user's
    /// home there, and its settings (asked for on connecting).
    there: Option<There>,
    client: Option<Client>,
    pub conn: ConnState,
    pub workspace: WorkspaceModel,
    ws_sub: Option<u64>,
    /// The daemon's thread list has arrived on this connection. Threads are
    /// only watched from then on: one remembered from last time may be gone.
    ws_ready: bool,
    /// Open thread views (subscribed).
    pub threads: HashMap<ThreadId, Entity<ThreadState>>,
    subs: HashMap<u64, ThreadId>,
    pub selected: Option<ThreadId>,
    /// Threads shown in this window: columns side by side, each a stack of
    /// panes top to bottom. The selected thread is the focused pane.
    pub layout: Vec<Vec<ThreadId>>,
    /// How many columns, and panes per column, fit (set by the window as
    /// it measures itself).
    pub max_cols: usize,
    pub max_rows: usize,
    /// Projects folded in the sidebar (shared by every window, kept across
    /// launches).
    pub collapsed: std::collections::HashSet<ProjectId>,
    /// Threads whose forks / spawned threads are folded in the sidebar.
    pub folded_threads: std::collections::HashSet<ThreadId>,
    /// Projects pinned to the top (sidebar and pickers), in pin order.
    pub pinned_projects: Vec<ProjectId>,
    /// Threads pinned to the top of the sidebar, in pin order.
    pub pinned_threads: Vec<ThreadId>,
    /// The GitHub account `gh` is signed in to: `None` = not asked yet,
    /// `Some(None)` = asked, none (yet).
    pub github_login: Option<Option<String>>,
    /// The next thread selected goes into a new pane (not the focused one).
    next_in_new_pane: bool,
    selection_revision: u64,
    /// Commands an agent offers in a folder, asked without a session
    /// (Codex's skills), by (harness, folder); `None` while asking.
    pub commands: HashMap<(String, String), Option<Vec<loft_protocol::SlashCommandInfo>>>,
    /// Harness for new threads (the last one the user picked).
    pub default_harness: HarnessId,
    /// The Automations page is showing in this window's main area (until
    /// a thread is picked).
    pub automations_open: bool,
    /// The Needs-Attention Inbox page is showing in this window's main area.
    pub inbox_open: bool,
    /// The Kanban Board page is showing in this window's main area.
    pub board_open: bool,
    /// Each project's actions (`.agentloft/config.toml`) as last read.
    pub(crate) actions: crate::actions::ActionCache,
    /// Messages the daemon didn't take (it couldn't be reached, say), for
    /// the composer to take back so nothing typed is lost.
    pub unsent: HashMap<ThreadId, Vec<Outgoing>>,
    /// A fork is being prepared (worktree and inherited context).
    forking: bool,
    /// Threads that finished a turn while not selected (sidebar dot).
    pub unread: std::collections::HashSet<ThreadId>,
    /// Inbox items explicitly marked read: thread id -> attention stamp at the
    /// time it was marked read. If the thread updates later, it reappears.
    pub inbox_read: HashMap<ThreadId, i64>,
    /// Model pickers' options per harness (`ListModels`).
    pub models: HashMap<HarnessId, Vec<loft_protocol::ModelInfo>>,
    /// Why the last `ListModels` for a harness failed.
    model_errors: HashMap<HarnessId, String>,
    /// Harnesses with an in-flight `ListModels` request (value = generation).
    models_loading: HashMap<HarnessId, u64>,
    models_req_gen: u64,
    /// Installed CLIs (`ProbeHarness`).
    pub harness_status: HashMap<HarnessId, loft_protocol::HarnessStatus>,
    /// Agents whose CLI is being updated now (`UpdateHarness`).
    pub updating_harnesses: std::collections::HashSet<HarnessId>,
    /// Worktrees and branches no active thread works in (Settings ▸
    /// Worktrees); `None` until asked, or while asking.
    pub worktree_leftovers: Option<Vec<loft_protocol::WorktreeLeftover>>,
    /// Each project's branches (`ListBranches`), for worktree bases.
    pub branches: HashMap<ProjectId, loft_protocol::BranchList>,
    branches_loading: std::collections::HashSet<ProjectId>,
    /// Agents switched off in Settings (hidden from pickers).
    pub disabled_agents: std::collections::HashSet<String>,
    /// User-defined `[[harness.acp]]` agents from `config.toml`.
    pub custom_acp: Vec<loft_config::CustomAcpConfig>,
    /// Cached Prompt Library templates per project (for inline `/` completion).
    pub prompts: HashMap<Option<ProjectId>, Vec<loft_protocol::PromptTemplate>>,
    prompts_loading: std::collections::HashSet<Option<ProjectId>>,
    /// `[browser]` in the settings (search engine, home page), kept
    /// current as the settings change.
    pub browser: loft_config::BrowserConfig,
    /// `[threads]` in the settings (compacting idle threads), kept current.
    pub threads_config: loft_config::ThreadsConfig,
    /// `[worktrees]` in the settings (cleaning up merged worktrees), kept
    /// current.
    pub worktrees_config: loft_config::WorktreeConfig,
    /// `[voice]` in the settings (dictation), kept current.
    pub voice: loft_config::VoiceConfig,
    /// `[pricing]` in the settings: API prices over the built-in ones.
    pub pricing: std::collections::BTreeMap<String, loft_config::ModelPrice>,
    /// The model prices the daemon fetched (models.dev), as it last saved them.
    pub price_catalog: Option<std::sync::Arc<loft_config::pricing::Catalog>>,
    /// Models left out of the pickers, per agent.
    pub hidden_models: HashMap<String, Vec<String>>,
    /// Terminal panes fed by `Topic::Terminal` subscriptions.
    terminals: HashMap<TerminalId, WeakEntity<TerminalPane>>,
    terminal_subs: HashMap<u64, TerminalId>,
    /// Pages of the daemon's browser being shown, and their subscriptions.
    pages: HashMap<loft_protocol::PageId, WeakEntity<crate::panel::page::PageView>>,
    page_subs: HashMap<u64, loft_protocol::PageId>,
    /// Device panels watching the list of simulators and emulators or one
    /// of them (ADR-0020), and their subscriptions (none while away).
    device_watch: Vec<DeviceWatch>,
    /// Each thread's Device tabs in this window: the device each shows and
    /// its name (kept in the session, so a restart shows them again).
    pub device_tabs: HashMap<ThreadId, Vec<crate::panel::device_tabs::DeviceTab>>,
    /// Every device's name, as the daemon's list last said.
    pub device_names: HashMap<loft_protocol::DeviceId, String>,
    /// Daemon pid of the current connection: a new pid means the daemon
    /// restarted and its PTYs are gone.
    daemon_pid: Option<u32>,
}

/// A Device panel watching a device topic, and the subscription that
/// carries it.
struct DeviceWatch {
    topic: Topic,
    view: WeakEntity<crate::panel::device::DeviceView>,
    sub: Option<u64>,
}

/// What `ui-sidebar.json` keeps, for every computer's projects and threads.
#[derive(Clone)]
struct Sidebar {
    collapsed: HashSet<ProjectId>,
    folded_threads: HashSet<ThreadId>,
    pinned_projects: Vec<ProjectId>,
    pinned_threads: Vec<ThreadId>,
    inbox_read: HashMap<ThreadId, i64>,
}

/// Where things are on an SSH host.
struct There {
    /// What the computer is called (not said by an older Agentloft).
    name: Option<String>,
    paths: Paths,
    user_home: std::path::PathBuf,
    config: loft_config::Config,
}

impl AppStore {
    pub fn new(
        runtime: crate::host::Runtime,
        paths: Paths,
        remote: Option<String>,
        cx: &mut Context<Self>,
    ) -> Self {
        let collapsed = load_collapsed(&paths);
        let folded_threads = load_folded_threads(&paths);
        let pinned_projects = load_list::<ProjectId>(&paths, "pinned_projects");
        let pinned_threads = load_list::<ThreadId>(&paths, "pinned_threads");
        let inbox_read = load_inbox_read(&paths);
        let mut this = Self {
            runtime,
            paths,
            remote,
            in_front: true,
            chats_canonical: Default::default(),
            failures: 0,
            attempt: 0,
            there: None,
            called: None,
            client: None,
            conn: ConnState::Connecting,
            workspace: WorkspaceModel::default(),
            ws_sub: None,
            ws_ready: false,
            threads: HashMap::new(),
            subs: HashMap::new(),
            selected: None,
            layout: Vec::new(),
            max_cols: 4,
            max_rows: 2,
            collapsed,
            folded_threads,
            pinned_projects,
            pinned_threads,
            github_login: None,
            next_in_new_pane: false,
            selection_revision: 0,
            commands: HashMap::new(),
            default_harness: HarnessId::claude(),
            automations_open: false,
            inbox_open: false,
            board_open: false,
            actions: Default::default(),
            unsent: HashMap::new(),
            forking: false,
            unread: Default::default(),
            inbox_read,
            models: HashMap::new(),
            model_errors: HashMap::new(),
            models_loading: HashMap::new(),
            models_req_gen: 0,
            harness_status: HashMap::new(),
            updating_harnesses: Default::default(),
            worktree_leftovers: None,
            branches: HashMap::new(),
            branches_loading: Default::default(),
            disabled_agents: Default::default(),
            custom_acp: Vec::new(),
            prompts: HashMap::new(),
            prompts_loading: Default::default(),
            browser: Default::default(),
            threads_config: Default::default(),
            worktrees_config: Default::default(),
            voice: Default::default(),
            pricing: Default::default(),
            price_catalog: None,
            hidden_models: HashMap::new(),
            terminals: HashMap::new(),
            terminal_subs: HashMap::new(),
            pages: HashMap::new(),
            page_subs: HashMap::new(),
            device_watch: Vec::new(),
            device_tabs: HashMap::new(),
            device_names: HashMap::new(),
            daemon_pid: None,
        };
        this.reload_agent_prefs(cx);
        this.connect(cx);
        this.watch_settings(cx);
        // Agents' new releases: the daemon asks npm or Homebrew at most
        // every six hours, so a long-open window asks it that often too.
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_secs(6 * 60 * 60))
                    .await;
                if this
                    .update(cx, |store, cx| store.probe_harnesses(cx))
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
        this
    }

    /// Settings can change outside the app (an agent, an editor): watch
    /// `config.toml` and the themes folder and apply changes as they come.
    fn watch_settings(&mut self, cx: &mut Context<Self>) {
        fn stamp(paths: &Paths) -> (Option<std::time::SystemTime>, Option<std::time::SystemTime>) {
            let modified = crate::host::modified;
            let themes = crate::host::list_files(&paths.themes_dir())
                .iter()
                .filter_map(|file| modified(file))
                .max();
            (modified(&paths.config_file()), themes)
        }
        let paths = self.paths.clone();
        let mut last = stamp(&paths);
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(1500))
                    .await;
                let now = stamp(&paths);
                if now == last {
                    continue;
                }
                let themes_changed = now.1 != last.1;
                last = now;
                let alive = this.update(cx, |store, cx| {
                    crate::theme::reload_if_changed(cx);
                    if themes_changed {
                        crate::theme::apply(cx);
                    }
                    store.reload_agent_prefs(cx);
                    cx.notify();
                });
                if alive.is_err() {
                    break;
                }
                // After the store's update: an open settings view reads the
                // store, which it can't while the store is being updated.
                cx.update(crate::settings::refresh);
            }
        })
        .detach();
    }

    fn connect(&mut self, cx: &mut Context<Self>) {
        self.conn = ConnState::Connecting;
        self.attempt += 1;
        cx.notify();
        let connecting = crate::host::connect(
            self.runtime.clone(),
            self.paths.clone(),
            self.remote.clone(),
            BUILD,
        );
        cx.spawn(
            async move |this: WeakEntity<Self>, cx: &mut AsyncApp| match connecting.await {
                Ok((client, rx)) => {
                    let ok = this
                        .update(cx, |store, cx| store.on_connected(client, cx))
                        .is_ok();
                    if ok {
                        pump(this, rx, cx).await;
                    }
                }
                Err(err) => {
                    tracing::error!("connect failed: {err:#}");
                    let Ok(wait) = this.update(cx, |store, cx| {
                        store.conn = ConnState::Disconnected(format!("{err:#}"));
                        store.failures += 1;
                        cx.notify();
                        // Another computer may be asleep or offline: try
                        // less often the longer it stays away, and less
                        // often still while nobody is looking at it.
                        let wait = if store.remote.is_some() {
                            let most = if store.in_front { 30 } else { 300 };
                            Duration::from_secs(2u64.pow(store.failures.min(9)).min(most))
                        } else {
                            Duration::from_secs(2)
                        };
                        (wait, store.attempt)
                    }) else {
                        return;
                    };
                    let (wait, attempt) = wait;
                    cx.background_executor().timer(wait).await;
                    let _ = this.update(cx, |store, cx| {
                        // Unless "Try again" already did.
                        if store.attempt == attempt {
                            store.connect(cx)
                        }
                    });
                }
            },
        )
        .detach();
    }

    fn on_connected(&mut self, client: Client, cx: &mut Context<Self>) {
        tracing::info!(daemon = %client.welcome().daemon_build, pid = client.welcome().daemon_pid, "connected");
        self.conn = ConnState::Connected;
        self.failures = 0;
        // Open threads are watched once the thread list is in (see
        // `on_workspace_snapshot`).
        self.subs.clear();
        self.ws_ready = false;
        self.ws_sub = Some(client.subscribe(Topic::Workspace));
        let pid = client.welcome().daemon_pid;
        let restarted = self.daemon_pid.is_some_and(|old| old != pid);
        self.daemon_pid = Some(pid);
        self.terminal_subs.clear();
        self.terminals.retain(|_, pane| pane.upgrade().is_some());
        let terminals = std::mem::take(&mut self.terminals);
        crate::host::set_client(Some(client.clone()));
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(host) = &self.remote {
            crate::host::set_remote_client(host, Some(client.clone()));
        }
        if self.remote.is_some() {
            self.ask_where_things_are_there(&client, cx);
        } else {
            // Another computer's Agentloft is updated there.
            let this = cx.weak_entity();
            cx.defer(move |cx| crate::updates::connected(this, cx));
        }
        self.client = Some(client);
        self.models_loading.clear();
        // Let the workspace and selected thread paint first before kicking off
        // CLI probes and model queries (each spawns agent subprocesses).
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            cx.background_executor()
                .timer(Duration::from_millis(350))
                .await;
            let _ = this.update(cx, |store, cx| {
                if matches!(store.conn, ConnState::Connected) {
                    store.probe_harnesses(cx);
                }
            });
        })
        .detach();
        // Pages: the ones the daemon still has are watched again; after a
        // restart its browser is gone, and each view opens a new page.
        self.page_subs.clear();
        self.pages.retain(|_, view| view.upgrade().is_some());
        let pages_allowed = self.pages_allowed();
        for (id, view) in std::mem::take(&mut self.pages) {
            if restarted {
                let _ = view.update(cx, |v, cx| v.on_lost(cx));
            } else if pages_allowed {
                self.subscribe_page(id, view);
            } else {
                // A browser session whose browser was turned off: the page
                // lives on in the daemon, and a later connection that may
                // use it picks it up again here.
                self.pages.insert(id, view);
            }
        }
        // Devices outlive their viewers' connections: watch them again.
        self.device_watch.retain(|w| w.view.upgrade().is_some());
        if let Some(client) = &self.client {
            for watch in &mut self.device_watch {
                watch.sub = pages_allowed.then(|| client.subscribe(watch.topic.clone()));
            }
        }
        let allowed = self.terminals_allowed();
        for (id, pane) in terminals {
            if restarted {
                // The old PTY died with the daemon; the pane opens a new one.
                let _ = pane.update(cx, |p, cx| p.on_lost(cx));
            } else if allowed {
                self.subscribe_terminal(id, pane, cx);
            } else {
                // A browser session whose terminals were turned off: the
                // shell lives on in the daemon, and a later connection that
                // may use it picks it up again here.
                self.terminals.insert(id, pane);
            }
        }
        cx.notify();
    }

    /// A model's name as the agent lists it (`gpt-6.1-sol` → its display
    /// name), else a tidied id.
    pub fn model_display(&self, harness: &HarnessId, model: &str) -> String {
        self.models
            .get(harness)
            .and_then(|list| {
                list.iter()
                    .find(|k| k.id == model || k.resolved_id.as_deref() == Some(model))
            })
            .map(|k| k.display_name.clone())
            .unwrap_or_else(|| crate::workspace::pretty_model(model))
    }

    /// Whether `harness`'s models are currently being fetched.
    pub fn is_models_loading(&self, harness: &HarnessId) -> bool {
        self.models_loading.contains_key(harness)
    }

    /// Fetch `harness`'s models unless they're already here.
    pub fn ensure_models(&mut self, harness: HarnessId, cx: &mut Context<Self>) {
        if !self.models.get(&harness).is_some_and(|m| !m.is_empty()) {
            self.fetch_models(harness, cx);
        }
    }

    /// Ask the daemon to re-query `harness`'s CLI for its current models,
    /// bypassing its cache.
    pub fn refresh_models(&mut self, harness: HarnessId, cx: &mut Context<Self>) {
        self.fetch_models_inner(harness, true, cx);
    }

    fn fetch_models(&mut self, harness: HarnessId, cx: &mut Context<Self>) {
        self.fetch_models_inner(harness, false, cx);
    }

    fn fetch_models_inner(&mut self, harness: HarnessId, refresh: bool, cx: &mut Context<Self>) {
        if !refresh && self.models_loading.contains_key(&harness) {
            return;
        }
        self.models_req_gen += 1;
        let seq = self.models_req_gen;
        self.models_loading.insert(harness.clone(), seq);
        cx.notify();
        let body = Request::ListModels {
            harness: harness.clone(),
            refresh,
        };
        self.request_result(body, cx, move |store, result, cx| {
            if store.models_loading.get(&harness) != Some(&seq) {
                return;
            }
            store.models_loading.remove(&harness);
            match result {
                Ok(Response::Models { models }) => {
                    store.model_errors.remove(&harness);
                    store.models.insert(harness, models);
                }
                Ok(_) => {}
                Err(err) => {
                    let had_models = store.models.get(&harness).is_some_and(|m| !m.is_empty());
                    store
                        .model_errors
                        .insert(harness.clone(), err.message.clone());
                    if refresh && had_models {
                        let name = crate::workspace::harness_name(&harness);
                        store.fail(
                            format!("Couldn't refresh {name}'s models: {}", err.message),
                            cx,
                        );
                    }
                }
            }
            cx.notify();
        });
    }

    /// What a model list shows while `harness` has no models: still
    /// asking, why asking failed, or that it offered none.
    pub fn models_note(&self, harness: &HarnessId) -> String {
        if self.models_loading.contains_key(harness) {
            return "Asking the agent for its models…".into();
        }
        if let Some(err) = self.model_errors.get(harness) {
            return format!("Couldn't get the agent's models: {err}");
        }
        match self.models.get(harness) {
            Some(_) => "The agent didn't list any models. It uses its own default.".into(),
            None => "Asking the agent for its models…".into(),
        }
    }

    /// Re-read the per-agent picker settings (on/off, hidden models).
    pub fn reload_agent_prefs(&mut self, cx: &mut Context<Self>) {
        let Ok(config) = crate::host::load_config(&self.paths) else {
            return;
        };
        self.browser = config.browser.clone();
        self.threads_config = config.threads.clone();
        self.worktrees_config = config.worktrees.clone();
        self.voice = config.voice.clone();
        self.pricing = config.pricing.clone();
        let file = loft_config::pricing::catalog_file(&self.paths);
        let fetched = self.price_catalog.as_ref().map(|c| c.fetched_at_ms);
        if let Some(catalog) = crate::host::read_to_string(&file)
            .ok()
            .and_then(|text| serde_json::from_str::<loft_config::pricing::Catalog>(&text).ok())
            .filter(|c| Some(c.fetched_at_ms) != fetched)
        {
            self.price_catalog = Some(std::sync::Arc::new(catalog));
        }
        self.disabled_agents.clear();
        self.hidden_models.clear();
        self.custom_acp = config.harness.acp.clone();
        for (id, h) in [
            (HarnessId::CLAUDE, &config.harness.claude),
            (HarnessId::CODEX, &config.harness.codex),
            (HarnessId::OPENCODE, &config.harness.opencode),
            (HarnessId::ANTIGRAVITY, &config.harness.antigravity),
            (HarnessId::KIRO, &config.harness.kiro),
        ] {
            if !h.enabled {
                self.disabled_agents.insert(id.to_owned());
            }
            if !h.hidden_models.is_empty() {
                self.hidden_models
                    .insert(id.to_owned(), h.hidden_models.clone());
            }
        }
        cx.notify();
    }

    /// Offer optional ACP agents once their CLI is found.
    pub fn available_harnesses(&self) -> Vec<(&'static str, &'static str)> {
        let mut out = vec![
            (HarnessId::CLAUDE, "Claude Code"),
            (HarnessId::CODEX, "Codex"),
        ];
        for (id, name) in [
            (HarnessId::OPENCODE, "OpenCode"),
            (HarnessId::ANTIGRAVITY, "Antigravity"),
            (HarnessId::KIRO, "Kiro"),
        ] {
            if self
                .harness_status
                .get(&HarnessId(id.into()))
                .is_some_and(|s| s.installed)
            {
                out.push((id, name));
            }
        }
        out.retain(|(id, _)| !self.disabled_agents.contains(*id));
        out
    }

    /// All available built-in agents plus any installed custom `[[harness.acp]]` agents.
    pub fn available_harnesses_all(&self) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = self
            .available_harnesses()
            .into_iter()
            .map(|(id, name)| (id.to_owned(), name.to_owned()))
            .collect();
        for custom in &self.custom_acp {
            let id = custom.id.trim();
            if id.is_empty() || out.iter().any(|(existing, _)| existing == id) {
                continue;
            }
            if self
                .harness_status
                .get(&HarnessId(id.to_owned()))
                .is_some_and(|s| s.installed)
            {
                let name = if custom.name.trim().is_empty() {
                    id.to_owned()
                } else {
                    custom.name.trim().to_owned()
                };
                out.push((id.to_owned(), name));
            }
        }
        out
    }

    /// Refresh which agent CLIs are installed (also after settings change).
    pub fn probe_harnesses(&mut self, cx: &mut Context<Self>) {
        let mut all: Vec<HarnessId> = [
            HarnessId::CLAUDE,
            HarnessId::CODEX,
            HarnessId::OPENCODE,
            HarnessId::ANTIGRAVITY,
            HarnessId::KIRO,
        ]
        .into_iter()
        .map(|h| HarnessId(h.into()))
        .collect();
        for custom in &self.custom_acp {
            let id = custom.id.trim();
            if !id.is_empty() && !all.iter().any(|h| h.as_str() == id) {
                all.push(HarnessId(id.to_owned()));
            }
        }
        for harness in all {
            let body = Request::ProbeHarness {
                harness: harness.clone(),
            };
            self.request_result(body, cx, move |store, result, cx| {
                if let Ok(Response::HarnessStatus { status }) = result {
                    let installed = status.installed;
                    store.harness_status.insert(harness.clone(), status);
                    store.notice_update(&harness, cx);
                    // Only query models for installed, enabled agents (avoids
                    // spawning ACP servers for missing or disabled CLIs).
                    if installed && !store.disabled_agents.contains(harness.as_str()) {
                        store.ensure_models(harness, cx);
                    }
                    cx.notify();
                }
            });
        }
    }

    /// Ensure saved prompts for `project_id` are cached for inline `/` completion.
    pub fn ensure_prompts(&mut self, project_id: Option<ProjectId>, cx: &mut Context<Self>) {
        if self.prompts.contains_key(&project_id)
            || !self.prompts_loading.insert(project_id.clone())
        {
            return;
        }
        let key = project_id.clone();
        self.request_result(
            Request::ListPrompts { project_id },
            cx,
            move |store, res, cx| {
                store.prompts_loading.remove(&key);
                if let Ok(Response::Prompts { prompts }) = res {
                    store.prompts.insert(key, prompts);
                    cx.emit(StoreEvent::CommandsUpdated);
                    cx.notify();
                }
            },
        );
    }

    /// Update the cached prompts after Prompt Library loads, saves, or deletes.
    pub fn set_prompts(
        &mut self,
        project_id: Option<ProjectId>,
        prompts: Vec<loft_protocol::PromptTemplate>,
        cx: &mut Context<Self>,
    ) {
        self.prompts.insert(project_id, prompts);
        cx.emit(StoreEvent::CommandsUpdated);
        cx.notify();
    }

    /// Ask the active workspace window to run a shell command in a terminal
    /// (used by 1-click agent login in Settings ▸ Agents).
    pub fn run_login_command(&mut self, command: String, cx: &mut Context<Self>) {
        cx.emit(StoreEvent::RunCommand(command));
    }

    /// The newer release of `harness`'s CLI, if one is out and the user
    /// would want to hear of it: the agent is on, and the CLI is on this
    /// computer (a browser or another computer's window can't update it).
    pub fn agent_update(&self, harness: &HarnessId) -> Option<&loft_protocol::HarnessUpdate> {
        if self.is_elsewhere() || self.disabled_agents.contains(harness.as_str()) {
            return None;
        }
        self.harness_status.get(harness)?.update.as_ref()
    }

    /// Some agent has a newer release (the sidebar's settings dot).
    pub fn any_agent_update(&self) -> bool {
        self.harness_status
            .keys()
            .any(|h| self.agent_update(h).is_some())
    }

    /// Toast a newer release once per release, whichever window saw it.
    fn notice_update(&mut self, harness: &HarnessId, cx: &mut Context<Self>) {
        #[derive(Default)]
        struct Noticed(std::collections::HashSet<(String, String)>);
        impl gpui_kit::Global for Noticed {}
        let Some(update) = self.agent_update(harness).cloned() else {
            return;
        };
        let key = (harness.as_str().to_owned(), update.version.clone());
        if !cx.default_global::<Noticed>().0.insert(key) {
            return;
        }
        cx.emit(StoreEvent::AgentUpdate {
            harness: harness.clone(),
            version: update.version,
            can_update: update.command.is_some(),
        });
    }

    /// Install the newer release of `harness`'s CLI (the daemon runs its
    /// package manager), with a progress toast until it's done.
    pub fn update_harness(&mut self, harness: HarnessId, cx: &mut Context<Self>) {
        if !self.updating_harnesses.insert(harness.clone()) {
            return;
        }
        let name = crate::workspace::harness_name(&harness);
        crate::workspace::close_update_toast(&harness, cx);
        cx.emit(StoreEvent::Progress {
            message: Some(format!("Updating {name}…")),
        });
        cx.notify();
        let body = Request::UpdateHarness {
            harness: harness.clone(),
        };
        self.request_result(body, cx, move |store, result, cx| {
            store.updating_harnesses.remove(&harness);
            cx.emit(StoreEvent::Progress { message: None });
            match result {
                Ok(Response::HarnessStatus { status }) => {
                    let message = match status.version.as_deref() {
                        Some(v) => format!(
                            "{name} updated to v{}",
                            crate::settings::agents::short_version(v).unwrap_or(v.to_owned())
                        ),
                        None => format!("{name} updated"),
                    };
                    store.harness_status.insert(harness.clone(), status);
                    store.refresh_models(harness, cx);
                    cx.emit(StoreEvent::Notify {
                        message,
                        error: false,
                    });
                }
                Ok(_) => {}
                Err(err) => store.fail(format!("Couldn't update {name}. {}", err.message), cx),
            }
            cx.notify();
        });
    }

    /// Route a terminal's replay/output/exit to `pane`.
    pub fn subscribe_terminal(
        &mut self,
        id: TerminalId,
        pane: WeakEntity<TerminalPane>,
        _cx: &mut Context<Self>,
    ) {
        self.terminal_subs.retain(|_, t| *t != id);
        if let Some(client) = &self.client {
            let sub = client.subscribe(Topic::Terminal(id.clone()));
            self.terminal_subs.insert(sub, id.clone());
        }
        self.terminals.insert(id, pane);
    }

    /// Watch a page of the daemon's browser for `view`.
    pub fn subscribe_page(
        &mut self,
        id: loft_protocol::PageId,
        view: WeakEntity<crate::panel::page::PageView>,
    ) {
        self.page_subs.retain(|_, page| *page != id);
        if let Some(client) = &self.client {
            let sub = client.subscribe(Topic::Page(id.clone()));
            self.page_subs.insert(sub, id.clone());
        }
        self.pages.insert(id, view);
    }

    pub fn forget_page(&mut self, id: &loft_protocol::PageId) {
        self.pages.remove(id);
        let subs: Vec<u64> = self
            .page_subs
            .iter()
            .filter(|(_, page)| *page == id)
            .map(|(sub, _)| *sub)
            .collect();
        for sub in subs {
            self.page_subs.remove(&sub);
            if let Some(client) = &self.client {
                client.unsubscribe(sub);
            }
        }
    }

    /// Remember the devices' names (a Device tab out of sight, which
    /// watches nothing, still names its device).
    fn name_devices(&mut self, devices: &[loft_protocol::DeviceInfo]) {
        for d in devices {
            self.device_names.insert(d.id.clone(), d.name.clone());
        }
    }

    /// Watch a device topic (the list, or one device) for a Device panel.
    pub fn watch_device(
        &mut self,
        topic: Topic,
        view: WeakEntity<crate::panel::device::DeviceView>,
    ) {
        let sub = self
            .client
            .as_ref()
            .filter(|_| self.pages_allowed())
            .map(|client| client.subscribe(topic.clone()));
        self.device_watch.push(DeviceWatch { topic, view, sub });
    }

    /// Stop watching what `view` watches that `which` picks.
    pub fn unwatch_device(&mut self, view: gpui_kit::EntityId, which: impl Fn(&Topic) -> bool) {
        let client = self.client.clone();
        self.device_watch.retain(|w| {
            let gone = w.view.entity_id() == view && which(&w.topic);
            if gone && let (Some(client), Some(sub)) = (&client, w.sub) {
                client.unsubscribe(sub);
            }
            !gone
        });
    }

    fn device_view(&self, sub_id: u64) -> Option<WeakEntity<crate::panel::device::DeviceView>> {
        self.device_watch
            .iter()
            .find(|w| w.sub == Some(sub_id))
            .map(|w| w.view.clone())
    }

    fn page_view(&self, sub_id: u64) -> Option<WeakEntity<crate::panel::page::PageView>> {
        self.pages.get(self.page_subs.get(&sub_id)?).cloned()
    }

    /// Whether this client may use the daemon's browser (a browser session
    /// only when the daemon allows it: `[web] allow_browser`, ADR-0017).
    pub fn pages_allowed(&self) -> bool {
        self.client
            .as_ref()
            .and_then(|client| client.welcome().remote.as_ref())
            .is_none_or(|remote| remote.browser)
    }

    pub fn forget_terminal(&mut self, id: &TerminalId) {
        self.terminals.remove(id);
        let subs: Vec<u64> = self
            .terminal_subs
            .iter()
            .filter(|(_, t)| *t == id)
            .map(|(s, _)| *s)
            .collect();
        for sub in subs {
            self.terminal_subs.remove(&sub);
            if let Some(client) = &self.client {
                client.unsubscribe(sub);
            }
        }
    }

    fn terminal_pane(&self, sub_id: u64) -> Option<WeakEntity<TerminalPane>> {
        let id = self.terminal_subs.get(&sub_id)?;
        self.terminals.get(id).cloned()
    }

    fn on_disconnected(&mut self, cx: &mut Context<Self>) {
        self.client = None;
        for watch in &mut self.device_watch {
            watch.sub = None;
        }
        self.ws_ready = false;
        crate::host::set_client(None);
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(host) = &self.remote {
            crate::host::set_remote_client(host, None);
        }
        self.conn = ConnState::Disconnected(match &self.remote {
            Some(host) => format!("Lost the connection to {host}. Reconnecting…"),
            None => "connection to agentloftd lost".into(),
        });
        cx.notify();
        // Reconnect (respawning the daemon if it died).
        let attempt = self.attempt;
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            cx.background_executor()
                .timer(Duration::from_millis(500))
                .await;
            let _ = this.update(cx, |store, cx| {
                if store.attempt == attempt {
                    store.connect(cx)
                }
            });
        })
        .detach();
    }

    fn on_client_event(&mut self, event: ClientEvent, cx: &mut Context<Self>) {
        match event {
            ClientEvent::Snapshot { sub_id, snapshot } => {
                if let Snapshot::Terminal {
                    terminal, replay, ..
                } = &snapshot
                {
                    if let Some(pane) = self.terminal_pane(sub_id) {
                        let _ =
                            pane.update(cx, |p, cx| p.on_replay(&replay.0, terminal.exited, cx));
                    }
                } else if let Snapshot::Devices { devices, support } = snapshot {
                    self.name_devices(&devices);
                    if let Some(view) = self.device_view(sub_id) {
                        let _ = view.update(cx, |v, cx| v.on_list(devices, support, cx));
                    }
                } else if let Snapshot::Device { device, frame, .. } = snapshot {
                    match self.device_view(sub_id) {
                        Some(view) => {
                            let _ = view.update(cx, |v, cx| {
                                v.on_state(device, cx);
                                if let Some(frame) = frame {
                                    v.on_frame(sub_id, frame.seq, frame.jpeg.0, frame.on_cover, cx);
                                }
                            });
                        }
                        None => {
                            if let (Some(client), Some(frame)) = (&self.client, frame) {
                                client.ack_page_frame(sub_id, frame.seq);
                            }
                        }
                    }
                } else if let Snapshot::Page { page, frame, .. } = snapshot {
                    if let Some(view) = self.page_view(sub_id) {
                        let _ = view.update(cx, |v, cx| {
                            v.on_state(page, cx);
                            if let Some(frame) = frame {
                                v.on_frame(sub_id, frame.seq, frame.jpeg.0, cx);
                            }
                        });
                    }
                } else if Some(sub_id) == self.ws_sub {
                    self.workspace.apply_snapshot(snapshot);
                    self.note_where_things_are();
                    self.on_workspace_snapshot(cx);
                    self.refresh_badge();
                    // Reopen the most recently active thread on launch.
                    if self.selected.is_none()
                        && let Some(first) = self
                            .workspace
                            .threads
                            .iter()
                            .find(|t| t.status != loft_protocol::ThreadStatus::Archived)
                    {
                        let id = first.id.clone();
                        self.show_thread(id, cx);
                    }
                    cx.notify();
                } else if let Some(id) = self.subs.get(&sub_id)
                    && let Some(entity) = self.threads.get(id)
                {
                    entity.update(cx, |t, cx| t.apply_snapshot(snapshot, cx));
                }
            }
            ClientEvent::Event { sub_id, event } => {
                if Some(sub_id) == self.ws_sub {
                    let before = match &event.event {
                        Event::ThreadUpdated { thread } => self
                            .workspace
                            .threads
                            .iter()
                            .find(|t| t.id == thread.id)
                            .map(|t| t.status),
                        _ => None,
                    };
                    let had_session = match &event.event {
                        Event::ThreadUpdated { thread } => self
                            .workspace
                            .threads
                            .iter()
                            .find(|t| t.id == thread.id)
                            .is_some_and(|t| t.native_session_id.is_some()),
                        _ => true,
                    };
                    let commands_changed = match &event.event {
                        Event::ThreadUpdated { thread } => self
                            .workspace
                            .threads
                            .iter()
                            .find(|t| t.id == thread.id)
                            .is_some_and(|t| {
                                t.command_info != thread.command_info
                                    || t.slash_commands != thread.slash_commands
                                    || t.harness != thread.harness
                            }),
                        _ => false,
                    };
                    if self.workspace.apply_event(&event) {
                        if matches!(
                            event.event,
                            Event::ThreadCreated { .. } | Event::ProjectAdded { .. }
                        ) {
                            self.note_where_things_are();
                        }
                        if let Event::ThreadUpdated { thread } = &event.event {
                            self.on_status_change(&thread.id, before, thread.status, cx);
                            self.refresh_parent(&thread.id, cx);
                            // A first session may have told the daemon which
                            // models this agent offers (ACP).
                            let session_started =
                                !had_session && thread.native_session_id.is_some();
                            let turn_ended = before == Some(loft_protocol::ThreadStatus::Running)
                                && thread.status != loft_protocol::ThreadStatus::Running;
                            if (session_started || turn_ended)
                                && self.models.get(&thread.harness).is_none_or(Vec::is_empty)
                            {
                                self.fetch_models(thread.harness.clone(), cx);
                            }
                            if commands_changed {
                                cx.emit(StoreEvent::CommandsUpdated);
                            }
                        }
                        // Deleted (here or from another window or agent).
                        if let Event::ThreadDeleted { thread_id } = &event.event {
                            self.forget_thread(thread_id, cx);
                        }
                        cx.notify();
                    }
                } else if let Some(id) = self.subs.get(&sub_id).cloned()
                    && let Some(entity) = self.threads.get(&id).cloned()
                {
                    entity.update(cx, |t, cx| t.apply_event(&event, cx));
                }
            }
            ClientEvent::Delta { sub_id, delta } => {
                if let Some(id) = self.subs.get(&sub_id)
                    && let Some(entity) = self.threads.get(id)
                {
                    entity.update(cx, |t, cx| t.apply_delta(&delta, cx));
                }
            }
            ClientEvent::TerminalOutput { sub_id, data, .. } => {
                if let Some(pane) = self.terminal_pane(sub_id) {
                    let _ = pane.update(cx, |p, cx| p.on_output(&data, cx));
                }
            }
            ClientEvent::TerminalExited { sub_id, code, .. } => {
                if let Some(pane) = self.terminal_pane(sub_id) {
                    let _ = pane.update(cx, |p, cx| p.on_exit(code, cx));
                }
            }
            ClientEvent::PageFrame {
                sub_id, seq, jpeg, ..
            } => match self.page_view(sub_id) {
                Some(view) => {
                    let _ = view.update(cx, |v, cx| v.on_frame(sub_id, seq, jpeg, cx));
                }
                // Nobody to show it to: don't hold the stream up.
                None => {
                    if let Some(client) = &self.client {
                        client.ack_page_frame(sub_id, seq);
                    }
                }
            },
            ClientEvent::PageState { sub_id, page } => {
                if let Some(view) = self.page_view(sub_id) {
                    let _ = view.update(cx, |v, cx| v.on_state(page, cx));
                }
            }
            ClientEvent::PageAction { sub_id, action, .. } => {
                if let Some(view) = self.page_view(sub_id) {
                    let _ = view.update(cx, |v, cx| v.on_action(action, cx));
                }
            }
            ClientEvent::PageClosed { sub_id, id, reason } => {
                let view = self.page_view(sub_id);
                self.forget_page(&id);
                if let Some(view) = view {
                    let _ = view.update(cx, |v, cx| v.on_closed(reason, cx));
                }
            }
            // An agent is using a thread's page of the daemon's browser.
            // An agent is using a thread's browser tab: its window shows it.
            ClientEvent::PageDriven { thread_id, page } => {
                cx.emit(StoreEvent::PageDriven {
                    thread_id,
                    page: Box::new(page),
                });
            }
            // A thread's tabs opened or closed somewhere: its windows follow.
            ClientEvent::PageTabs { thread_id, pages } => {
                cx.emit(StoreEvent::PageTabs { thread_id, pages });
            }
            // Simulators and emulators (ADR-0020), for Device panels.
            ClientEvent::DeviceFrame {
                sub_id,
                seq,
                jpeg,
                on_cover,
                ..
            } => match self.device_view(sub_id) {
                Some(view) => {
                    let _ = view.update(cx, |v, cx| v.on_frame(sub_id, seq, jpeg, on_cover, cx));
                }
                // Nobody to show it to: don't hold the stream up.
                None => {
                    if let Some(client) = &self.client {
                        client.ack_page_frame(sub_id, seq);
                    }
                }
            },
            ClientEvent::DeviceState { sub_id, device } => {
                if let Some(view) = self.device_view(sub_id) {
                    let _ = view.update(cx, |v, cx| v.on_state(device, cx));
                }
            }
            ClientEvent::DeviceList {
                sub_id,
                devices,
                support,
            } => {
                self.name_devices(&devices);
                if let Some(view) = self.device_view(sub_id) {
                    let _ = view.update(cx, |v, cx| v.on_list(devices, support, cx));
                }
            }
            // An agent is using a device for a thread: its window shows it.
            ClientEvent::DeviceDriven { thread_id, device } => {
                cx.emit(StoreEvent::DeviceDriven {
                    thread_id,
                    device: Box::new(device),
                });
            }
            ClientEvent::Fatal(err) => self.fail(err.message, cx),
            ClientEvent::Disconnected => self.on_disconnected(cx),
        }
    }

    /// Unread dots, the Dock badge and bounce for thread status changes.
    fn on_status_change(
        &mut self,
        id: &ThreadId,
        before: Option<loft_protocol::ThreadStatus>,
        after: loft_protocol::ThreadStatus,
        cx: &mut Context<Self>,
    ) {
        use loft_protocol::ThreadStatus::*;
        let finished =
            matches!(before, Some(Running | WaitingApproval)) && matches!(after, Idle | Error);
        let needs_you = after == WaitingApproval && before != Some(WaitingApproval);
        if finished && !(self.in_front && self.selected.as_ref() == Some(id)) {
            self.unread.insert(id.clone());
        }
        if finished || needs_you {
            let thread = self.workspace.threads.iter().find(|t| &t.id == id);
            let title = thread.map(|t| t.title.clone()).unwrap_or_default();
            let agent = thread
                .map(|t| crate::workspace::harness_name(&t.harness))
                .unwrap_or("The agent");
            // What it waits on, when the thread is loaded here.
            let asks = self
                .threads
                .get(id)
                .and_then(|t| t.read(cx).model.as_ref())
                .and_then(|m| m.open_requests().map(|r| r.kind).next());
            // A browser tab it handed over (ADR-0017 §9): what for.
            let handover = thread.and_then(|t| t.handover.clone());
            let headline = if needs_you {
                match (asks, handover) {
                    (Some(loft_protocol::RequestKind::Question), _) => {
                        format!("{agent} has a question")
                    }
                    (Some(loft_protocol::RequestKind::Plan), _) => {
                        format!("{agent} has a plan for you")
                    }
                    (Some(loft_protocol::RequestKind::Secret), _) => {
                        format!("{agent} requests a secret")
                    }
                    (None, Some(reason)) => format!("{agent} needs you in the browser: {reason}"),
                    _ => format!("{agent} needs your approval"),
                }
            } else if after == Error {
                format!("{agent} stopped with an error")
            } else {
                format!("{agent} finished")
            };
            crate::attention::request(cx, &headline, &title, id.as_str());
        }
        self.refresh_badge();
    }

    /// Dock badge: threads waiting for approval.
    fn refresh_badge(&self) {
        let waiting = self
            .workspace
            .threads
            .iter()
            .filter(|t| t.status == loft_protocol::ThreadStatus::WaitingApproval)
            .count();
        crate::attention::set_waiting(self.remote.as_deref(), waiting);
    }

    // -- actions ------------------------------------------------------------

    /// A thread's live state, loading it if needed (without selecting it).
    /// Threads `parent`'s agent started that are still running.
    fn live_spawned(&self, parent: &ThreadId) -> std::collections::HashSet<ThreadId> {
        self.workspace
            .threads
            .iter()
            .filter(|t| {
                t.parent.as_ref().is_some_and(|p| {
                    &p.thread_id == parent && p.kind == loft_protocol::ForkKind::Spawned
                }) && (matches!(
                    t.status,
                    loft_protocol::ThreadStatus::Running
                        | loft_protocol::ThreadStatus::WaitingApproval
                ) || t.is_waiting())
            })
            .map(|t| t.id.clone())
            .collect()
    }

    /// A spawned thread changed: its parent's cards follow.
    fn refresh_parent(&mut self, child: &ThreadId, cx: &mut Context<Self>) {
        let Some(parent) = self
            .workspace
            .threads
            .iter()
            .find(|t| &t.id == child)
            .and_then(|t| t.parent.clone())
            .filter(|p| p.kind == loft_protocol::ForkKind::Spawned)
        else {
            return;
        };
        if let Some(entity) = self.threads.get(&parent.thread_id).cloned() {
            let live = self.live_spawned(&parent.thread_id);
            entity.update(cx, |t, cx| t.set_live_spawned(live, cx));
        }
    }

    pub fn ensure_thread(&mut self, id: &ThreadId, cx: &mut Context<Self>) -> Entity<ThreadState> {
        if let Some(entity) = self.threads.get(id) {
            return entity.clone();
        }
        let store = cx.entity().downgrade();
        let elsewhere = self.is_elsewhere();
        let entity = cx.new(|cx| {
            let mut thread = ThreadState::new(id.clone(), store, cx);
            thread.elsewhere = elsewhere;
            thread
        });
        let live = self.live_spawned(id);
        entity.update(cx, |t, cx| t.set_live_spawned(live, cx));
        self.threads.insert(id.clone(), entity.clone());
        if self.ws_ready
            && let Some(client) = &self.client
        {
            let sub = client.subscribe(Topic::Thread(id.clone()));
            self.subs.insert(sub, id.clone());
        }
        entity
    }

    /// On another computer: its threads' and projects' images
    /// come from its daemon.
    fn note_where_things_are(&self) {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(host) = &self.remote {
            crate::host::note_remote(
                host,
                self.workspace.threads.iter().map(|t| t.id.clone()),
                self.workspace.projects.iter().map(|p| p.id.clone()),
            );
        }
    }

    /// The daemon's thread list is in: let go of threads it no longer has
    /// (one deleted since this window last showed it, say), then watch the
    /// open ones.
    fn on_workspace_snapshot(&mut self, cx: &mut Context<Self>) {
        let gone: Vec<ThreadId> = self
            .threads
            .keys()
            .chain(self.layout.iter().flatten())
            .chain(self.selected.iter())
            .filter(|id| !self.workspace.threads.iter().any(|t| &t.id == *id))
            .cloned()
            .collect();
        for id in gone {
            self.forget_thread(&id, cx);
        }
        self.ws_ready = true;
        let Some(client) = &self.client else {
            return;
        };
        for id in self.threads.keys() {
            if !self.subs.values().any(|watched| watched == id) {
                let sub = client.subscribe(Topic::Thread(id.clone()));
                self.subs.insert(sub, id.clone());
            }
        }
    }

    /// The person picked `id`: show it, and this computer if its window
    /// shows another.
    pub fn select_thread(&mut self, id: ThreadId, cx: &mut Context<Self>) {
        self.show_thread(id, cx);
        cx.emit(StoreEvent::Front);
    }

    /// Make `id` the thread this computer shows, without bringing the
    /// computer to the front of its window.
    pub fn show_thread(&mut self, id: ThreadId, cx: &mut Context<Self>) {
        self.selection_revision = self.selection_revision.wrapping_add(1);
        self.automations_open = false;
        self.inbox_open = false;
        self.board_open = false;
        self.ensure_thread(&id, cx);
        self.unread.remove(&id);
        // Into a pane: its own if open, else a new one when asked (beside
        // the focused one while columns fit, else under it), else the
        // focused pane's place.
        if self.pane_at(&id).is_none() {
            let focused = self.selected.clone().and_then(|s| self.pane_at(&s));
            let new_pane = std::mem::take(&mut self.next_in_new_pane);
            match focused {
                Some((c, r)) if !new_pane => self.layout[c][r] = id.clone(),
                Some((c, r)) => {
                    if self.layout.len() < self.max_cols {
                        self.layout.insert(c + 1, vec![id.clone()]);
                    } else if self.layout[c].len() < self.max_rows {
                        self.layout[c].insert(r + 1, id.clone());
                    } else {
                        self.layout[c][r] = id.clone();
                    }
                }
                None => self.layout.push(vec![id.clone()]),
            }
        }
        self.next_in_new_pane = false;
        self.selected = Some(id);
        cx.notify();
    }

    /// Ask (once) which commands `harness` offers in `cwd`.
    pub fn ensure_commands(&mut self, harness: &str, cwd: &str, cx: &mut Context<Self>) {
        let key = (harness.to_owned(), cwd.to_owned());
        if self.commands.contains_key(&key) || self.client.is_none() {
            return;
        }
        self.commands.insert(key.clone(), None);
        let body = Request::ListCommands {
            harness: HarnessId(harness.to_owned()),
            cwd: cwd.to_owned(),
        };
        // Background discovery: don't flash an error toast if an agent isn't
        // installed or signed in yet.
        self.request_result(body, cx, move |s, result, cx| {
            if let Ok(Response::Commands { commands }) = result {
                s.commands.insert(key, Some(commands));
                cx.emit(StoreEvent::CommandsUpdated);
                cx.notify();
            }
        });
    }

    /// Show `thread` in a pane of its own beside the focused one.
    pub fn open_pane(&mut self, thread: ThreadId, cx: &mut Context<Self>) {
        self.next_in_new_pane = true;
        self.select_thread(thread, cx);
    }

    /// The next thread selected (e.g. one being created) gets a new pane.
    pub fn expect_new_pane(&mut self) {
        self.next_in_new_pane = true;
    }

    /// Fold or unfold projects in the sidebar (and remember it).
    pub fn set_collapsed(
        &mut self,
        projects: &[ProjectId],
        collapsed: bool,
        cx: &mut Context<Self>,
    ) {
        for p in projects {
            if collapsed {
                self.collapsed.insert(p.clone());
            } else {
                self.collapsed.remove(p);
            }
        }
        self.save_sidebar(cx);
        cx.notify();
    }

    /// Fold or unfold the threads under `thread` in the sidebar.
    pub fn set_thread_folded(&mut self, thread: ThreadId, folded: bool, cx: &mut Context<Self>) {
        if folded {
            self.folded_threads.insert(thread);
        } else {
            self.folded_threads.remove(&thread);
        }
        self.save_sidebar(cx);
        cx.notify();
    }

    /// Pin a project to the top, or unpin it.
    pub fn toggle_pinned(&mut self, project: ProjectId, cx: &mut Context<Self>) {
        match self.pinned_projects.iter().position(|p| *p == project) {
            Some(at) => {
                self.pinned_projects.remove(at);
            }
            None => self.pinned_projects.push(project),
        }
        self.save_sidebar(cx);
        cx.notify();
    }

    /// Pin threads to the top of the sidebar, or unpin them.
    pub fn set_threads_pinned(&mut self, threads: &[ThreadId], pin: bool, cx: &mut Context<Self>) {
        for t in threads {
            let at = self.pinned_threads.iter().position(|p| p == t);
            match (pin, at) {
                (true, None) => self.pinned_threads.push(t.clone()),
                (false, Some(at)) => {
                    self.pinned_threads.remove(at);
                }
                _ => {}
            }
        }
        self.save_sidebar(cx);
        cx.notify();
    }

    pub fn mark_inbox_read(&mut self, id: ThreadId, stamp: i64, cx: &mut Context<Self>) {
        self.unread.remove(&id);
        self.inbox_read.insert(id, stamp);
        self.save_sidebar(cx);
        cx.notify();
    }

    pub fn mark_inbox_unread(&mut self, id: &ThreadId, cx: &mut Context<Self>) {
        if self.inbox_read.remove(id).is_some() {
            self.save_sidebar(cx);
            cx.notify();
        }
    }

    pub fn mark_all_inbox_read(&mut self, items: Vec<(ThreadId, i64)>, cx: &mut Context<Self>) {
        self.unread.clear();
        for (id, stamp) in items {
            self.inbox_read.insert(id, stamp);
        }
        self.save_sidebar(cx);
        cx.notify();
    }

    /// Remember what is folded, pinned and read, and tell the other stores:
    /// they all keep the one file, each with every computer's in it.
    fn save_sidebar(&self, cx: &mut Context<Self>) {
        let (me, kept) = (cx.entity_id(), self.sidebar());
        cx.defer(move |cx| {
            for store in crate::windows::stores(cx) {
                if store.entity_id() != me {
                    let kept = kept.clone();
                    store.update(cx, |s, cx| {
                        s.set_sidebar(kept);
                        cx.notify();
                    });
                }
            }
        });
        let projects: Vec<&str> = self.collapsed.iter().map(|p| p.as_str()).collect();
        let threads: Vec<&str> = self.folded_threads.iter().map(|t| t.as_str()).collect();
        let pinned: Vec<&str> = self.pinned_projects.iter().map(|p| p.as_str()).collect();
        let pinned_threads: Vec<&str> = self.pinned_threads.iter().map(|t| t.as_str()).collect();
        let inbox_read: HashMap<&str, i64> = self
            .inbox_read
            .iter()
            .map(|(id, &at)| (id.as_str(), at))
            .collect();
        if let Ok(json) = serde_json::to_vec_pretty(&serde_json::json!({
            "collapsed": projects, "folded_threads": threads, "pinned_projects": pinned,
            "pinned_threads": pinned_threads, "inbox_read": inbox_read,
        })) {
            let _ = crate::host::write(&sidebar_file(&self.paths), &json);
        }
    }

    fn sidebar(&self) -> Sidebar {
        Sidebar {
            collapsed: self.collapsed.clone(),
            folded_threads: self.folded_threads.clone(),
            pinned_projects: self.pinned_projects.clone(),
            pinned_threads: self.pinned_threads.clone(),
            inbox_read: self.inbox_read.clone(),
        }
    }

    fn set_sidebar(&mut self, kept: Sidebar) {
        self.collapsed = kept.collapsed;
        self.folded_threads = kept.folded_threads;
        self.pinned_projects = kept.pinned_projects;
        self.pinned_threads = kept.pinned_threads;
        self.inbox_read = kept.inbox_read;
    }

    /// Where `thread` is shown: (column, row).
    pub fn pane_at(&self, thread: &ThreadId) -> Option<(usize, usize)> {
        self.layout
            .iter()
            .enumerate()
            .find_map(|(c, col)| col.iter().position(|t| t == thread).map(|r| (c, r)))
    }

    /// Every thread shown, column by column.
    pub fn panes(&self) -> Vec<ThreadId> {
        self.layout.iter().flatten().cloned().collect()
    }

    /// Take `thread` out of the layout (dropping a column left empty).
    fn take_pane(&mut self, thread: &ThreadId) -> Option<(usize, usize)> {
        let (c, r) = self.pane_at(thread)?;
        self.layout[c].remove(r);
        if self.layout[c].is_empty() {
            self.layout.remove(c);
        }
        Some((c, r))
    }

    /// Close a pane; the focus moves to its neighbour.
    pub fn close_pane(&mut self, thread: &ThreadId, cx: &mut Context<Self>) {
        if self.panes().len() <= 1 {
            return;
        }
        let Some((c, r)) = self.take_pane(thread) else {
            return;
        };
        if self.selected.as_ref() == Some(thread) {
            let c = c.min(self.layout.len() - 1);
            let r = r.min(self.layout[c].len() - 1);
            self.selected = Some(self.layout[c][r].clone());
        }
        cx.notify();
    }

    /// Drop `thread` on the pane at (`c`, `r`): beside it, above or below it,
    /// or (`Center`) in its place, the two swapping if `thread` was shown.
    /// It gets the focus.
    pub fn place_pane(
        &mut self,
        thread: ThreadId,
        (c, r): (usize, usize),
        zone: DropZone,
        max_panes: usize,
        cx: &mut Context<Self>,
    ) {
        let target = self.layout.get(c).and_then(|col| col.get(r)).cloned();
        let Some(target) = target else {
            return;
        };
        if target == thread {
            return;
        }
        if zone == DropZone::Center {
            match self.pane_at(&thread) {
                Some((fc, fr)) => {
                    self.layout[fc][fr] = target;
                    self.layout[c][r] = thread.clone();
                }
                None => self.layout[c][r] = thread.clone(),
            }
            self.select_thread(thread, cx);
            return;
        }
        // Move it if shown; else it's one more pane (if there's room).
        let shown = self.take_pane(&thread).is_some();
        if !shown && self.panes().len() >= max_panes {
            if let Some((tc, tr)) = self.pane_at(&target) {
                self.layout[tc][tr] = thread.clone();
            }
            self.select_thread(thread, cx);
            return;
        }
        let Some((tc, tr)) = self.pane_at(&target) else {
            return;
        };
        let stack = matches!(zone, DropZone::Top | DropZone::Bottom);
        if stack && self.layout[tc].len() < self.max_rows {
            let at = if zone == DropZone::Top { tr } else { tr + 1 };
            self.layout[tc].insert(at, thread.clone());
        } else if !stack && self.layout.len() < self.max_cols {
            let at = if zone == DropZone::Left { tc } else { tc + 1 };
            self.layout.insert(at, vec![thread.clone()]);
        } else {
            // No room that way: stack it instead, or take the target's place.
            if !stack && self.layout[tc].len() < self.max_rows {
                self.layout[tc].insert(tr + 1, thread.clone());
            } else if stack && self.layout.len() < self.max_cols {
                self.layout.insert(tc + 1, vec![thread.clone()]);
            } else {
                self.layout[tc][tr] = thread.clone();
            }
        }
        self.select_thread(thread, cx);
    }

    /// The SSH host whose Agentloft this is, if not this computer's.
    pub fn remote(&self) -> Option<&str> {
        self.remote.as_deref()
    }

    /// What to call the computer this is, if it isn't this one: the name the
    /// person gave it, else its own, or until that is known (and from an
    /// older Agentloft) its host.
    pub fn computer(&self) -> Option<String> {
        let host = self.remote.as_deref()?;
        if let Some(called) = &self.called {
            return Some(called.clone());
        }
        let name = self.there.as_ref().and_then(|there| there.name.clone());
        Some(name.unwrap_or_else(|| host.rsplit('@').next().unwrap_or(host).to_owned()))
    }

    /// Call this computer `name` (`None`: by its own name).
    pub(crate) fn set_called(&mut self, name: Option<String>, cx: &mut Context<Self>) {
        self.called = name;
        cx.notify();
    }

    pub fn is_in_front(&self) -> bool {
        self.in_front
    }

    /// Its window shows this computer now (or another). What it shows is
    /// seen, and one that couldn't be reached is tried again.
    pub fn set_in_front(&mut self, in_front: bool, cx: &mut Context<Self>) {
        self.in_front = in_front;
        if in_front {
            if let Some(selected) = &self.selected {
                self.unread.remove(selected);
            }
            self.retry_now(cx);
        }
        cx.notify();
    }

    /// The daemon runs on another computer: its files and apps aren't
    /// this one's (no Finder, no editor, no reading its paths directly).
    pub fn is_elsewhere(&self) -> bool {
        crate::host::IS_WEB || self.remote.is_some()
    }

    /// Try to connect now (after a failure), rather than at the next retry.
    pub fn retry_now(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.conn, ConnState::Connected | ConnState::Connecting) {
            self.failures = 0;
            self.connect(cx);
        }
    }

    pub fn paths(&self) -> &Paths {
        &self.paths
    }

    /// Whether this client may open terminals. The desktop app always may;
    /// a browser session only when the daemon allows it (`[web]
    /// allow_terminal`, ADR-0016).
    pub fn terminals_allowed(&self) -> bool {
        self.client
            .as_ref()
            .and_then(|client| client.welcome().remote.as_ref())
            .is_none_or(|remote| remote.terminal)
    }

    pub fn client(&self) -> Option<Client> {
        self.client.clone()
    }

    /// The folder a thread works in, if the thread is loaded.
    pub fn thread_cwd(&self, thread_id: &ThreadId, cx: &App) -> Option<String> {
        let state = self.threads.get(thread_id)?.read(cx);
        Some(state.model.as_ref()?.thread.cwd.clone())
    }

    pub fn open_file(&mut self, thread_id: ThreadId, rel_path: String, cx: &mut Context<Self>) {
        cx.emit(StoreEvent::OpenFile {
            thread_id,
            rel_path,
        });
    }

    pub fn open_agent(&mut self, thread_id: ThreadId, item_id: ItemId, cx: &mut Context<Self>) {
        cx.emit(StoreEvent::OpenAgent { thread_id, item_id });
    }

    pub fn open_turn_diff(
        &mut self,
        thread_id: ThreadId,
        turn_id: loft_protocol::TurnId,
        path: Option<String>,
        cx: &mut Context<Self>,
    ) {
        cx.emit(StoreEvent::OpenTurnDiff {
            thread_id,
            turn_id,
            path,
        });
    }

    pub fn selected_thread(&self) -> Option<Entity<ThreadState>> {
        self.selected
            .as_ref()
            .and_then(|id| self.threads.get(id).cloned())
    }

    /// Tell the user something went wrong (an error toast).
    pub(crate) fn fail(&mut self, message: impl Into<String>, cx: &mut Context<Self>) {
        cx.emit(StoreEvent::Notify {
            message: message.into(),
            error: true,
        });
    }

    /// Fire a request; errors are shown to the user as a toast.
    pub fn request(
        &mut self,
        body: Request,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, Response, &mut Context<Self>) + 'static,
    ) {
        // Not connected: the "reconnecting" banner already says so.
        let Some(client) = self.client.clone() else {
            return;
        };
        let fut = client.request(body);
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let result: Result<Response, ErrorBody> = fut.await;
            let _ = this.update(cx, |store, cx| match result {
                Ok(resp) => then(store, resp, cx),
                Err(err) => store.fail(err.message, cx),
            });
        })
        .detach();
    }

    /// Create or clone a project (`CreateProject` / `CloneProject`), then
    /// open a new thread in it.
    pub fn make_project(&mut self, request: Request, cx: &mut Context<Self>) {
        self.request(request, cx, |store, resp, cx| {
            if let Response::Project { project } = resp {
                store.new_thread(project.id, cx);
            }
        });
    }

    /// On an SSH host, learn where things are on it: its Agentloft home,
    /// its user's home, and its settings (for where projects go).
    fn ask_where_things_are_there(&mut self, client: &Client, cx: &mut Context<Self>) {
        let pending = client.request(Request::UiFiles { known: None });
        cx.spawn(async move |this, cx| {
            if let Ok(Response::UiFiles { files: Some(files) }) = pending.await {
                let config = toml::from_str(&files.config_toml).unwrap_or_default();
                let _ = this.update(cx, |store, cx| {
                    store.there = Some(There {
                        name: files.computer.filter(|n| !n.trim().is_empty()),
                        paths: Paths::new(&files.home),
                        user_home: files.user_home.into(),
                        config,
                    });
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// Agentloft's folders on the computer the daemon runs on.
    fn daemon_paths(&self) -> Paths {
        match (&self.remote, &self.there) {
            (Some(_), Some(there)) => there.paths.clone(),
            // Not known yet: nothing on this computer will do.
            (Some(_), None) => Paths::new("~/.agentloft"),
            (None, _) => self.paths.clone(),
        }
    }

    /// The user's home folder on the computer the daemon runs on.
    fn daemon_user_home(&self) -> std::path::PathBuf {
        match (&self.remote, &self.there) {
            (Some(_), Some(there)) => there.user_home.clone(),
            (Some(_), None) => "~".into(),
            (None, _) => crate::host::user_home(),
        }
    }

    /// A `[projects]` folder setting, `~` expanded, if set.
    fn projects_setting(
        &self,
        pick: impl Fn(&loft_config::ProjectsConfig) -> Option<String>,
    ) -> Option<std::path::PathBuf> {
        let home = self.daemon_user_home();
        let config = match (&self.remote, &self.there) {
            (Some(_), Some(there)) => Some(there.config.clone()),
            (Some(_), None) => None,
            (None, _) => crate::host::load_config(&self.paths).ok(),
        };
        config
            .and_then(|c| pick(&c.projects))
            .map(|d| d.trim().to_owned())
            .filter(|d| !d.is_empty())
            .map(|d| match d.strip_prefix('~') {
                Some(rest) => home.join(rest.trim_start_matches('/')),
                None => d.into(),
            })
    }

    /// Where Add Project's folder browser opens and clones go: Settings ▸
    /// Projects ▸ "Add project starts in", else the home folder.
    pub fn projects_base(&self) -> std::path::PathBuf {
        self.projects_setting(|p| p.base_dir.clone())
            .unwrap_or_else(|| self.daemon_user_home())
    }

    /// Where new projects (made from a name) go: Settings ▸ Projects ▸ "New
    /// projects go in", else ~/.agentloft/projects.
    pub fn new_projects_dir(&self) -> std::path::PathBuf {
        self.projects_setting(|p| p.new_dir.clone())
            .unwrap_or_else(|| self.daemon_paths().projects_dir())
    }

    pub fn projects_parent(&self) -> String {
        // A browser session may only clone where projects are kept.
        let parent = if crate::host::IS_WEB {
            self.new_projects_dir()
        } else {
            self.projects_base()
        };
        parent.to_string_lossy().into_owned()
    }

    /// Ask (once) which GitHub account `gh` is signed in to.
    pub fn ensure_github_login(&mut self, cx: &mut Context<Self>) {
        if self.github_login.is_some() {
            return;
        }
        self.github_login = Some(None);
        self.request(Request::GitHubLogin, cx, |store, resp, cx| {
            if let Response::Text { text } = resp
                && !text.is_empty()
            {
                store.github_login = Some(Some(text));
                cx.notify();
            }
        });
    }

    /// Use the image at `path` as the project's icon (`None`: automatic).
    /// A chosen file is copied into ~/.agentloft/icons, so it stays put.
    pub fn set_project_icon(
        &mut self,
        project_id: ProjectId,
        path: Option<std::path::PathBuf>,
        cx: &mut Context<Self>,
    ) {
        let icon = match path {
            None => None,
            Some(src) => {
                let dir = self.paths.home.join("icons");
                let ext = src
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or("png")
                    .to_ascii_lowercase();
                // A new name each time: images are cached by path.
                let dest = dir.join(format!(
                    "{}-{}.{ext}",
                    project_id.as_str(),
                    web_time::SystemTime::now()
                        .duration_since(web_time::UNIX_EPOCH)
                        .map_or(0, |d| d.as_millis())
                ));
                match std::fs::create_dir_all(&dir).and_then(|_| std::fs::copy(&src, &dest)) {
                    Ok(_) => Some(dest.to_string_lossy().into_owned()),
                    Err(e) => {
                        self.fail(format!("Couldn't use that image: {e}"), cx);
                        return;
                    }
                }
            }
        };
        crate::host::forget_project_icons();
        self.request(
            Request::SetProjectIcon { project_id, icon },
            cx,
            |_, _, _| {},
        );
    }

    /// What new threads in a project start with.
    pub fn set_project_defaults(
        &mut self,
        project_id: ProjectId,
        defaults: loft_protocol::ProjectDefaults,
        cx: &mut Context<Self>,
    ) {
        self.request(
            Request::SetProjectDefaults {
                project_id,
                defaults,
            },
            cx,
            |_, _, _| {},
        );
    }

    pub fn rename_project(&mut self, project_id: ProjectId, name: String, cx: &mut Context<Self>) {
        self.request(
            Request::RenameProject { project_id, name },
            cx,
            |_, _, _| {},
        );
    }

    /// Remove a project from Agentloft (its threads too; files stay).
    pub fn remove_project(&mut self, project_id: ProjectId, cx: &mut Context<Self>) {
        self.pinned_projects.retain(|p| *p != project_id);
        self.collapsed.remove(&project_id);
        self.save_sidebar(cx);
        self.request(Request::RemoveProject { project_id }, cx, |_, _, _| {});
    }

    pub fn add_project(&mut self, path: String, cx: &mut Context<Self>) {
        self.request(Request::AddProject { path, name: None }, cx, |_, _, _| {});
    }

    /// The built-in "Chats" project (threads without a project): its root
    /// is Agentloft's chats folder.
    pub fn is_chats(&self, project: &loft_protocol::Project) -> bool {
        let dir = self.daemon_paths().chats_dir();
        let root = std::path::Path::new(&project.root_path);
        if root == dir {
            return true;
        }
        if self.remote.is_some() {
            return false;
        }
        // Asked for every project in every frame: the disk is asked once
        // (and again while the folder isn't there yet).
        let mut known = self.chats_canonical.borrow_mut();
        if known.as_ref().is_none_or(|(of, _)| *of != dir) {
            *known = loft_config::canonicalize(&dir).ok().map(|real| (dir, real));
        }
        known.as_ref().is_some_and(|(_, real)| root == real)
    }

    /// A chat: a thread without a project (an unsent one is reused).
    pub fn new_chat(&mut self, cx: &mut Context<Self>) {
        let chats: Vec<ProjectId> = self
            .workspace
            .projects
            .iter()
            .filter(|p| self.is_chats(p))
            .map(|p| p.id.clone())
            .collect();
        let blank = self
            .workspace
            .threads
            .iter()
            .find(|t| {
                chats.contains(&t.project_id)
                    && t.status != ThreadStatus::Archived
                    && !t.is_started()
                    && t.draft_text().is_none()
            })
            .map(|t| t.id.clone());
        if let Some(id) = blank {
            self.select_thread(id.clone(), cx);
            cx.emit(StoreEvent::FocusComposer { thread_id: id });
            return;
        }
        // Its computer comes forward now, not once the thread is made.
        cx.emit(StoreEvent::Front);
        let revision = self.selection_revision;
        let new_pane = std::mem::take(&mut self.next_in_new_pane);
        self.request(
            Request::CreateChat {
                harness: self.default_harness.clone(),
            },
            cx,
            move |store, resp, cx| {
                if let Response::Thread { thread } = resp
                    && store.selection_revision == revision
                {
                    store.next_in_new_pane = new_pane;
                    let thread_id = thread.id.clone();
                    // (Not `select_thread`: gone on to another computer
                    // meanwhile, it waits there.)
                    store.show_thread(thread.id, cx);
                    cx.emit(StoreEvent::FocusComposer { thread_id });
                }
            },
        );
    }

    /// Open a new thread in `project_id`. It isn't really started until the
    /// first message, so an untouched one (no messages, no draft) is reused
    /// rather than piling up empty threads.
    pub fn new_thread(&mut self, project_id: ProjectId, cx: &mut Context<Self>) {
        let blank = self
            .workspace
            .threads
            .iter()
            .find(|t| {
                t.project_id == project_id
                    && t.status != ThreadStatus::Archived
                    && t.parent.is_none()
                    && !t.is_started()
                    && t.draft_text().is_none()
            })
            .map(|t| t.id.clone());
        if let Some(id) = blank {
            self.select_thread(id.clone(), cx);
            cx.emit(StoreEvent::FocusComposer { thread_id: id });
            return;
        }
        cx.emit(StoreEvent::Front);
        let revision = self.selection_revision;
        let new_pane = std::mem::take(&mut self.next_in_new_pane);
        self.request(
            Request::CreateThread {
                project_id,
                harness: self.default_harness.clone(),
                title: None,
            },
            cx,
            move |store, resp, cx| {
                if let Response::Thread { thread } = resp
                    && store.selection_revision == revision
                {
                    store.next_in_new_pane = new_pane;
                    let thread_id = thread.id.clone();
                    store.show_thread(thread.id, cx);
                    cx.emit(StoreEvent::FocusComposer { thread_id });
                }
            },
        );
    }

    /// Switch a thread to another harness (before its first message, or
    /// between turns with cross-harness context handoff).
    pub fn set_thread_harness(
        &mut self,
        thread_id: ThreadId,
        harness: HarnessId,
        cx: &mut Context<Self>,
    ) {
        let started = self
            .threads
            .get(&thread_id)
            .and_then(|t| t.read(cx).model.as_ref())
            .is_some_and(|m| !m.turns.is_empty());
        if !started {
            self.default_harness = harness.clone();
        }
        self.request(
            Request::SetThreadHarness {
                thread_id,
                harness,
                model: None,
                effort: None,
            },
            cx,
            |_, _, _| {},
        );
    }

    /// Like [`Self::request`], but the callback also gets errors.
    fn request_result(
        &mut self,
        body: Request,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, Result<Response, ErrorBody>, &mut Context<Self>) + 'static,
    ) {
        let fut: std::pin::Pin<Box<dyn Future<Output = Result<Response, ErrorBody>>>> =
            match self.client.clone() {
                Some(client) => Box::pin(client.request(body)),
                None => Box::pin(async {
                    Err(ErrorBody::new(
                        loft_protocol::ErrorCode::Internal,
                        "not connected to agentloftd",
                    ))
                }),
            };
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let result = fut.await;
            let _ = this.update(cx, |store, cx| then(store, result, cx));
        })
        .detach();
    }

    /// An error toast in this store's windows.
    pub fn toast_error(&mut self, message: String, cx: &mut Context<Self>) {
        cx.emit(StoreEvent::Notify {
            message,
            error: true,
        });
    }

    fn notify_result(&mut self, result: Result<String, ErrorBody>, cx: &mut Context<Self>) {
        let (message, error) = match result {
            Ok(message) => (message, false),
            Err(err) => (err.message, true),
        };
        cx.emit(StoreEvent::Notify { message, error });
    }

    /// Refresh a project's branch list.
    pub fn fetch_branches(&mut self, project_id: ProjectId, cx: &mut Context<Self>) {
        if !self.branches_loading.insert(project_id.clone()) {
            return;
        }
        let body = Request::ListBranches {
            project_id: project_id.clone(),
        };
        self.request_result(body, cx, move |store, result, cx| {
            store.branches_loading.remove(&project_id);
            if let Ok(Response::Branches { branches }) = result {
                store.branches.insert(project_id, branches);
                cx.notify();
            }
        });
    }

    /// Load a project's branches once.
    pub fn ensure_branches(&mut self, project_id: &ProjectId, cx: &mut Context<Self>) {
        if !self.branches.contains_key(project_id) {
            self.fetch_branches(project_id.clone(), cx);
        }
    }

    /// Project checkout or a new worktree (before the first message),
    /// starting from `base` (`None` = the main branch).
    pub fn set_thread_workspace(
        &mut self,
        thread_id: ThreadId,
        worktree: bool,
        base: Option<loft_protocol::WorktreeBase>,
        cx: &mut Context<Self>,
    ) {
        let body = Request::SetThreadWorkspace {
            thread_id,
            worktree,
            base,
        };
        self.request_result(body, cx, |store, result, cx| {
            if let Err(err) = result {
                store.notify_result(Err(err), cx);
            }
        });
    }

    /// Squash-merge a worktree thread back into its base branch.
    pub fn merge_thread(&mut self, thread_id: ThreadId, cx: &mut Context<Self>) {
        let body = Request::MergeThread {
            thread_id,
            message: None,
        };
        self.request_result(body, cx, |store, result, cx| {
            let result = result.map(|r| match r {
                Response::Text { text } => text,
                _ => "Merged".into(),
            });
            store.notify_result(result, cx);
        });
    }

    /// Remove a worktree whose work is in its base (and per the settings
    /// its branch); the thread stays and gets a new one with its next
    /// message.
    pub fn clean_up_worktree(&mut self, thread_id: ThreadId, cx: &mut Context<Self>) {
        let body = Request::CleanUpWorktree { thread_id };
        self.request_result(body, cx, |store, result, cx| {
            let result = result.map(|r| match r {
                Response::Thread { thread } => match thread.workspace {
                    loft_protocol::ThreadWorkspace::Released { tip: Some(_), .. } => {
                        "Worktree and branch removed".into()
                    }
                    _ => "Worktree removed".into(),
                },
                _ => "Worktree removed".into(),
            });
            store.notify_result(result, cx);
        });
    }

    /// Bring back the branch a worktree cleanup deleted.
    pub fn restore_branch(&mut self, thread_id: ThreadId, cx: &mut Context<Self>) {
        let body = Request::RestoreBranch { thread_id };
        self.request_result(body, cx, |store, result, cx| {
            store.notify_result(result.map(|_| "Branch restored".into()), cx);
        });
    }

    /// Worktrees and branches no active thread works in, into
    /// `worktree_leftovers` (`None` while asking).
    pub fn fetch_worktree_leftovers(&mut self, cx: &mut Context<Self>) {
        self.worktree_leftovers = None;
        cx.notify();
        self.request_result(Request::WorktreeLeftovers, cx, |store, result, cx| {
            match result {
                Ok(Response::WorktreeLeftovers { leftovers }) => {
                    store.worktree_leftovers = Some(leftovers);
                }
                Ok(_) => store.worktree_leftovers = Some(Vec::new()),
                Err(err) => {
                    store.worktree_leftovers = Some(Vec::new());
                    store.notify_result(Err(err), cx);
                }
            }
            cx.notify();
        });
    }

    /// Remove these leftovers (each checked again by the daemon), then
    /// list what is left.
    pub fn remove_worktree_leftovers(
        &mut self,
        leftovers: Vec<loft_protocol::WorktreeLeftover>,
        cx: &mut Context<Self>,
    ) {
        let body = Request::RemoveWorktreeLeftovers { leftovers };
        self.request_result(body, cx, |store, result, cx| {
            let result = result.map(|r| match r {
                Response::Text { text } => text,
                _ => "Removed".into(),
            });
            store.notify_result(result, cx);
            store.fetch_worktree_leftovers(cx);
        });
    }

    /// Fork into `harness` (ADR-0011) and open it with context already saved.
    /// `at_turn` forks from the end of that turn instead of the latest.
    pub fn fork_thread(
        &mut self,
        thread_id: ThreadId,
        harness: HarnessId,
        at_turn: Option<loft_protocol::TurnId>,
        cx: &mut Context<Self>,
    ) {
        if self.forking {
            return;
        }
        self.forking = true;
        cx.emit(StoreEvent::Progress {
            message: Some("Creating fork…".into()),
        });
        let body = Request::ForkThread {
            thread_id,
            harness: Some(harness),
            share_workspace: false,
            at_turn,
        };
        self.request_result(body, cx, |store, result, cx| {
            store.forking = false;
            cx.emit(StoreEvent::Progress { message: None });
            match result {
                Ok(Response::Forked { thread, .. }) => {
                    store.select_thread(thread.id.clone(), cx);
                    cx.emit(StoreEvent::FocusComposer {
                        thread_id: thread.id,
                    });
                }
                Ok(_) => {}
                Err(err) => store.notify_result(Err(err), cx),
            }
        });
    }

    pub fn rename_thread(&mut self, thread_id: ThreadId, title: String, cx: &mut Context<Self>) {
        let body = Request::RenameThread { thread_id, title };
        self.request_result(body, cx, |store, result, cx| {
            if let Err(err) = result {
                store.notify_result(Err(err), cx);
            }
        });
    }

    pub fn unarchive_thread(&mut self, thread_id: ThreadId, cx: &mut Context<Self>) {
        let body = Request::UnarchiveThread {
            thread_id: thread_id.clone(),
        };
        self.request_result(body, cx, move |store, result, cx| match result {
            Ok(_) => store.select_thread(thread_id, cx),
            Err(err) => store.notify_result(Err(err), cx),
        });
    }

    /// Restore the thread's files to before `turn_id`.
    /// Ask what a failed turn asked again, as a new turn.
    pub fn retry_turn(
        &mut self,
        thread_id: ThreadId,
        turn_id: loft_protocol::TurnId,
        cx: &mut Context<Self>,
    ) {
        self.request(Request::RetryTurn { thread_id, turn_id }, cx, |_, _, _| {});
    }

    pub fn revert_turn(
        &mut self,
        thread_id: ThreadId,
        turn_id: loft_protocol::TurnId,
        cx: &mut Context<Self>,
    ) {
        let body = Request::RevertTurn { thread_id, turn_id };
        self.request_result(body, cx, |store, result, cx| {
            let result = result.map(|r| match r {
                Response::Text { text } => text,
                _ => "Files restored".into(),
            });
            store.notify_result(result, cx);
        });
    }

    /// Have Agentloft ask GitHub about the thread's pull request now (or
    /// look for one on its branch). What is new comes as a thread update;
    /// no pull request, or no `gh`, is nothing to tell the user.
    pub fn refresh_pull_request(&mut self, thread_id: ThreadId, cx: &mut Context<Self>) {
        self.request_result(Request::RefreshPullRequest { thread_id }, cx, |_, _, _| {});
    }

    /// Push the worktree branch and open a PR with `gh`; opens it in the
    /// browser when done. The thread shows it from then on (it comes with
    /// the thread's update).
    pub fn create_pull_request(&mut self, thread_id: ThreadId, cx: &mut Context<Self>) {
        cx.emit(StoreEvent::Progress {
            message: Some("Pushing and opening a pull request…".into()),
        });
        self.request_result(
            Request::CreatePullRequest { thread_id },
            cx,
            |store, result, cx| {
                cx.emit(StoreEvent::Progress { message: None });
                match result {
                    Ok(Response::Text { text: url }) => {
                        // What `gh` printed (on another computer, maybe).
                        crate::file_links::open_outside(&url, cx);
                        store.notify_result(Ok(format!("Pull request: {url}")), cx);
                    }
                    Ok(_) => {}
                    Err(err) => store.notify_result(Err(err), cx),
                }
            },
        );
    }

    pub fn archive_thread(&mut self, thread_id: ThreadId, force: bool, cx: &mut Context<Self>) {
        let body = Request::ArchiveThread {
            thread_id: thread_id.clone(),
            force,
        };
        self.request_result(body, cx, move |store, result, cx| match result {
            Ok(_) => {
                store.on_archived(&thread_id, cx);
                store.notify_result(Ok("Thread archived".into()), cx);
            }
            Err(err) if err.code == loft_protocol::ErrorCode::Conflict && !force => {
                cx.emit(StoreEvent::ConfirmArchive {
                    thread_id,
                    reason: err.message,
                });
            }
            Err(err) => store.notify_result(Err(err), cx),
        });
    }

    /// Delete a thread for good (after the user confirmed).
    pub fn delete_thread(&mut self, thread_id: ThreadId, cx: &mut Context<Self>) {
        let body = Request::DeleteThread {
            thread_id: thread_id.clone(),
        };
        self.request_result(body, cx, move |store, result, cx| match result {
            Ok(_) => {
                store.forget_thread(&thread_id, cx);
                store.notify_result(Ok("Thread deleted".into()), cx);
            }
            Err(err) => store.notify_result(Err(err), cx),
        });
    }

    /// A thread is gone for good: close its pane and drop what we held for
    /// it, so nothing asks the daemon about it again.
    fn forget_thread(&mut self, thread_id: &ThreadId, cx: &mut Context<Self>) {
        self.on_archived(thread_id, cx);
        self.threads.remove(thread_id);
        self.unread.remove(thread_id);
        self.unsent.remove(thread_id);
        let subs: Vec<u64> = self
            .subs
            .iter()
            .filter(|(_, id)| *id == thread_id)
            .map(|(sub, _)| *sub)
            .collect();
        for sub in subs {
            self.subs.remove(&sub);
            if let Some(client) = &self.client {
                client.unsubscribe(sub);
            }
        }
        cx.notify();
    }

    /// Move the selection off an archived (or deleted) thread, and close
    /// its pane.
    fn on_archived(&mut self, thread_id: &ThreadId, cx: &mut Context<Self>) {
        if self.selected.as_ref() != Some(thread_id) {
            // Shown beside the focused thread: just that pane goes.
            if self.take_pane(thread_id).is_some() {
                cx.notify();
            }
            return;
        }
        let next = self
            .workspace
            .threads
            .iter()
            .find(|t| &t.id != thread_id && t.status != loft_protocol::ThreadStatus::Archived)
            .map(|t| t.id.clone());
        // Its pane goes too (or shows the next thread if it was the last).
        if self.panes().len() > 1 {
            self.take_pane(thread_id);
            self.selected = self.panes().first().cloned();
            cx.notify();
            return;
        }
        self.take_pane(thread_id);
        self.selected = None;
        if let Some(id) = next {
            self.show_thread(id, cx);
        }
        cx.notify();
    }

    // -- the queue (the daemon holds it; `ThreadModel::queue` mirrors it) ----

    /// Hold a message until the running turn completes (the daemon sends
    /// it then, whether or not this window is still open). If the daemon
    /// doesn't take it, it goes back to the composer.
    pub fn enqueue(&mut self, thread_id: ThreadId, message: Outgoing, cx: &mut Context<Self>) {
        let body = Request::Enqueue {
            thread_id: thread_id.clone(),
            text: message.text.clone(),
            attachments: message.attachments(),
        };
        self.hand_over(thread_id, message, body, cx, |_, _, _, _| false);
    }

    /// A message into the running turn. If it can't go in (the agent can't
    /// take one mid-turn, say), it waits in the queue instead, and nothing
    /// is lost.
    pub fn steer(&mut self, thread_id: ThreadId, message: Outgoing, cx: &mut Context<Self>) {
        let body = Request::Steer {
            thread_id: thread_id.clone(),
            text: message.text.clone(),
            attachments: message.attachments(),
        };
        self.hand_over(
            thread_id,
            message,
            body,
            cx,
            |store, thread_id, message, cx| {
                store.enqueue(thread_id, message, cx);
                true
            },
        );
    }

    /// Send `body`, which carries `message`. Refused: `otherwise` may deal
    /// with it (and say so); if it doesn't, the message goes back to the
    /// composer.
    fn hand_over(
        &mut self,
        thread_id: ThreadId,
        message: Outgoing,
        body: Request,
        cx: &mut Context<Self>,
        otherwise: fn(&mut Self, ThreadId, Outgoing, &mut Context<Self>) -> bool,
    ) {
        let Some(client) = self.client.clone() else {
            self.give_back(thread_id, message, cx);
            return;
        };
        let fut = client.request(body);
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let result = fut.await;
            let _ = this.update(cx, |store, cx| {
                if let Err(err) = result {
                    store.fail(err.message, cx);
                    if !otherwise(store, thread_id.clone(), message.clone(), cx) {
                        store.give_back(thread_id, message, cx);
                    }
                }
            });
        })
        .detach();
    }

    fn give_back(&mut self, thread_id: ThreadId, message: Outgoing, cx: &mut Context<Self>) {
        self.unsent
            .entry(thread_id.clone())
            .or_default()
            .push(message);
        cx.emit(StoreEvent::Unsent { thread_id });
    }

    /// A queued message as the daemon holds it.
    pub fn queued(
        &self,
        thread_id: &ThreadId,
        id: u64,
        cx: &gpui_kit::App,
    ) -> Option<loft_protocol::QueuedMessage> {
        let thread = self.threads.get(thread_id)?.read(cx);
        thread
            .model
            .as_ref()?
            .queue
            .iter()
            .find(|m| m.id == id)
            .cloned()
    }

    /// Take a queued message out of line.
    pub fn dequeue(&mut self, thread_id: &ThreadId, id: u64, cx: &mut Context<Self>) {
        let thread_id = thread_id.clone();
        self.request(Request::Dequeue { thread_id, id }, cx, |_, _, _| {});
    }

    /// Send a queued message now: into the running turn (the agent reads
    /// it at its next step; nothing stops), or as the next turn when none
    /// is running. The rest stay queued.
    pub fn send_queued_now(&mut self, thread_id: ThreadId, id: u64, cx: &mut Context<Self>) {
        self.request(Request::SendQueued { thread_id, id }, cx, |_, _, _| {});
    }

    /// Move queued message `id` to where message `to` is (moving down, it
    /// lands after it; up, before). The first in line goes next. By id, so
    /// a message sent meanwhile doesn't shift the wrong one.
    pub fn move_queued(&mut self, thread_id: &ThreadId, id: u64, to: u64, cx: &mut Context<Self>) {
        let thread_id = thread_id.clone();
        self.request(Request::MoveQueued { thread_id, id, to }, cx, |_, _, _| {});
    }

    /// For a thread its agent's usage limit stopped: carry on by itself
    /// when the limit resets, or don't.
    pub fn resume_at_reset(&mut self, thread_id: ThreadId, on: bool, cx: &mut Context<Self>) {
        self.request(Request::ResumeAtReset { thread_id, on }, cx, |_, _, _| {});
    }

    /// Say something in a thread as the user, from outside the composer
    /// (a button in a view the agent drew): sent now, or queued behind the
    /// turn that is running, as a typed message would be.
    pub fn say(&mut self, thread_id: ThreadId, text: String, cx: &mut Context<Self>) {
        let running = self.threads.get(&thread_id).is_some_and(|t| {
            t.read(cx)
                .model
                .as_ref()
                .is_some_and(|m| m.running_turn().is_some())
        });
        if running {
            self.enqueue(thread_id, Outgoing::new(text, Vec::new()), cx);
        } else {
            self.send_message(thread_id, text, Vec::new(), cx);
        }
    }

    /// Send a composer message; if the daemon refuses it (or we're
    /// disconnected), put its text and images back into the composer so
    /// nothing typed is lost.
    pub fn send_outgoing(
        &mut self,
        thread_id: ThreadId,
        message: Outgoing,
        cx: &mut Context<Self>,
    ) {
        let body = Request::SendMessage {
            thread_id: thread_id.clone(),
            text: message.text.clone(),
            attachments: message.attachments(),
        };
        self.hand_over(thread_id, message, body, cx, |_, _, _, _| false);
    }

    pub fn send_message(
        &mut self,
        thread_id: ThreadId,
        text: String,
        attachments: Vec<Attachment>,
        cx: &mut Context<Self>,
    ) {
        let body = Request::SendMessage {
            thread_id,
            text,
            attachments,
        };
        self.request(body, cx, |_, _, _| {});
    }

    pub fn set_permission_mode(
        &mut self,
        thread_id: ThreadId,
        mode: Option<loft_protocol::PermissionMode>,
        cx: &mut Context<Self>,
    ) {
        self.request(
            Request::SetPermissionMode { thread_id, mode },
            cx,
            |_, _, _| {},
        );
    }

    /// Compact idle threads before a message (`threads.compact_when_idle`,
    /// for every thread); the daemon reads it at the next message.
    pub fn set_compact_when_idle(&mut self, on: bool, cx: &mut Context<Self>) {
        // On is the default.
        let value = if on {
            loft_config::SettingValue::Unset
        } else {
            loft_config::SettingValue::Bool(false)
        };
        if let Err(err) =
            crate::host::write_setting(&self.paths, &["threads", "compact_when_idle"], value)
        {
            self.fail(format!("Couldn't save: {err:#}"), cx);
            return;
        }
        self.threads_config.compact_when_idle = on;
        self.request(Request::ReloadConfig, cx, |_, _, _| {});
        cx.notify();
    }

    pub fn set_model(
        &mut self,
        thread_id: ThreadId,
        model: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.request(Request::SetModel { thread_id, model }, cx, |_, _, _| {});
    }

    pub fn set_effort(
        &mut self,
        thread_id: ThreadId,
        effort: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.request(Request::SetEffort { thread_id, effort }, cx, |_, _, _| {});
    }

    /// Save a thread's unsent composer text (empty clears it).
    pub fn set_draft(&mut self, thread_id: ThreadId, text: String, cx: &mut Context<Self>) {
        self.request(Request::SetDraft { thread_id, text }, cx, |_, _, _| {});
    }

    /// Stop one running subagent.
    pub fn stop_subagent(&mut self, thread_id: ThreadId, item_id: ItemId, cx: &mut Context<Self>) {
        self.request(
            Request::StopSubagent { thread_id, item_id },
            cx,
            |_, _, _| {},
        );
    }

    pub fn interrupt(&mut self, thread_id: ThreadId, cx: &mut Context<Self>) {
        self.request(Request::Interrupt { thread_id }, cx, |_, _, _| {});
    }

    pub fn respond(
        &mut self,
        thread_id: ThreadId,
        request_id: RequestId,
        decision: DecisionKind,
        cx: &mut Context<Self>,
    ) {
        self.respond_with(thread_id, request_id, decision, None, cx);
    }

    /// Answer a request, with answers to its questions or feedback on its
    /// plan.
    pub fn respond_with(
        &mut self,
        thread_id: ThreadId,
        request_id: RequestId,
        decision: DecisionKind,
        reply: Option<loft_protocol::RequestReply>,
        cx: &mut Context<Self>,
    ) {
        self.request(
            Request::RespondRequest {
                thread_id,
                request_id,
                decision,
                reply,
            },
            cx,
            |_, _, _| {},
        );
    }

    /// Submit (or cancel) an out-of-band secret request. The value goes
    /// straight to the daemon for host-side delivery and never enters chat
    /// history, transcripts, or logs.
    pub fn submit_secret(
        &mut self,
        thread_id: ThreadId,
        request_id: RequestId,
        value: Option<loft_protocol::SecretString>,
        cx: &mut Context<Self>,
        on_result: impl FnOnce(Result<(), String>, &mut AsyncApp) + 'static,
    ) {
        let Some(client) = self.client.clone() else {
            return;
        };
        let fut = client.request(Request::SubmitSecret {
            thread_id,
            request_id,
            value,
        });
        cx.spawn(
            async move |this: WeakEntity<Self>, cx: &mut AsyncApp| match fut.await {
                Ok(_) => on_result(Ok(()), cx),
                Err(err) => {
                    let msg = err.message.clone();
                    let _ = this.update(cx, |store, cx| store.fail(err.message, cx));
                    on_result(Err(msg), cx);
                }
            },
        )
        .detach();
    }
}

/// How often a reply being written is drawn again (its fade-in's pace).
const STREAM_EVERY: Duration = Duration::from_millis(33);

/// Drain client events into the store until the connection ends.
async fn pump(
    this: WeakEntity<AppStore>,
    mut rx: UnboundedReceiver<ClientEvent>,
    cx: &mut AsyncApp,
) {
    while let Some(event) = rx.recv().await {
        let disconnected = matches!(event, ClientEvent::Disconnected);
        if this
            .update(cx, |store, cx| store.on_client_event(event, cx))
            .is_err()
        {
            return;
        }
        if disconnected {
            return;
        }
    }
}

/// Inbox items to mark read, and when each last changed.
pub type InboxItems = Vec<(ThreadId, i64)>;

/// Mark everything in the Inbox read: each computer's store with its items.
pub fn mark_all_inbox_read(items: Vec<(Entity<AppStore>, InboxItems)>, cx: &mut App) {
    // One store keeps what is read on every computer and tells the others
    // (`save_sidebar`); the unread dots are each one's own.
    let mut all = Vec::new();
    for (store, items) in &items {
        all.extend(items.iter().cloned());
        store.update(cx, |s, cx| {
            s.unread.clear();
            cx.notify();
        });
    }
    if let Some((store, _)) = items.first() {
        store.update(cx, |s, cx| s.mark_all_inbox_read(all, cx));
    }
}

fn sidebar_file(paths: &Paths) -> std::path::PathBuf {
    paths.home.join("ui-sidebar.json")
}

/// The projects folded in the sidebar last time.
fn load_collapsed(paths: &Paths) -> std::collections::HashSet<ProjectId> {
    crate::host::read(&sidebar_file(paths))
        .ok()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        .and_then(|v| v.get("collapsed").cloned())
        .and_then(|v| serde_json::from_value::<Vec<ProjectId>>(v).ok())
        .unwrap_or_default()
        .into_iter()
        .collect()
}

fn load_list<T: serde::de::DeserializeOwned>(paths: &Paths, key: &str) -> Vec<T> {
    crate::host::read(&sidebar_file(paths))
        .ok()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        .and_then(|v| v.get(key).cloned())
        .and_then(|v| serde_json::from_value::<Vec<T>>(v).ok())
        .unwrap_or_default()
}

fn load_folded_threads(paths: &Paths) -> std::collections::HashSet<ThreadId> {
    crate::host::read(&sidebar_file(paths))
        .ok()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        .and_then(|v| v.get("folded_threads").cloned())
        .and_then(|v| serde_json::from_value::<Vec<ThreadId>>(v).ok())
        .unwrap_or_default()
        .into_iter()
        .collect()
}

fn load_inbox_read(paths: &Paths) -> HashMap<ThreadId, i64> {
    crate::host::read(&sidebar_file(paths))
        .ok()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        .and_then(|v| v.get("inbox_read").cloned())
        .and_then(|v| serde_json::from_value::<HashMap<String, i64>>(v).ok())
        .unwrap_or_default()
        .into_iter()
        .map(|(id, at)| (ThreadId(id), at))
        .collect()
}

/// Where on a pane a dragged thread is dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DropZone {
    Left,
    Right,
    Top,
    Bottom,
    Center,
}

/// Compact counts for a turn's work header ("12 steps · 28 reads · 14 cmds").
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkStats {
    pub steps: usize,
    pub reads: usize,
    pub edits: usize,
    pub commands: usize,
    pub searches: usize,
    pub fetches: usize,
    pub mcp: usize,
    pub agents: usize,
    pub other: usize,
}

impl WorkStats {
    /// Compact label for the right side of a turn's work header.
    pub fn label(&self) -> Option<String> {
        if self.steps == 0 {
            return None;
        }
        let mut parts = Vec::new();
        parts.push(format!(
            "{} {}",
            self.steps,
            if self.steps == 1 { "step" } else { "steps" }
        ));
        let kinds = [
            (self.edits, "edit", "edits"),
            (self.reads, "read", "reads"),
            (self.commands, "cmd", "cmds"),
            (self.searches, "search", "searches"),
            (self.agents, "agent", "agents"),
            (self.fetches, "page", "pages"),
            (self.mcp, "MCP", "MCP"),
            (self.other, "tool", "tools"),
        ];
        for (n, one, many) in kinds.into_iter().filter(|(n, _, _)| *n > 0).take(3) {
            parts.push(format!("{n} {}", if n == 1 { one } else { many }));
        }
        Some(parts.join(" · "))
    }
}

/// A display row in the timeline. Consecutive tool calls fold into one
/// group row; each finished turn gets a footer row.
#[derive(Debug, Clone, PartialEq)]
pub enum Row {
    Item(usize),
    /// A run of top-level tool calls (item indices).
    ToolGroup {
        members: Vec<usize>,
    },
    /// A turn's work (thinking, tools, interim notes) under one header:
    /// "Working for 12s" while it runs, "Worked for 1m 58s ›" after.
    Work {
        turn_ix: usize,
        open: bool,
        stats: WorkStats,
    },
    /// Older completed steps folded into one expandable bar during a running turn.
    WorkRollup {
        key: ItemId,
        steps: usize,
        tools: Vec<usize>,
        expanded: bool,
    },
    /// One step of a turn's work on the timeline rail: an optional thought
    /// paired with the tool calls it immediately led to.
    WorkStep {
        reasoning: Option<usize>,
        tools: Vec<usize>,
        active: bool,
        first: bool,
        last: bool,
    },
    /// The agent is between steps (or hasn't answered yet).
    Pending,
    /// No turn running, but background work the agent started is.
    Waiting,
    /// A report asked for with `/context` or `/usage` (index into `cards`).
    Card(usize),
    TurnFooter {
        turn_ix: usize,
    },
    /// The agent's usage limit stopped the thread: when it resets, and
    /// whether the thread carries on then.
    Limit,
    /// The worktree's work is all in its base (offer to clean it up), or
    /// it was cleaned up (the next message makes a new one).
    Worktree,
    /// A message of yours waiting for the turn to end (its id in the
    /// thread's queue): the last rows, in the order they'll go.
    Queued(u64),
}

impl Row {
    fn same_kind(&self, other: &Self) -> bool {
        std::mem::discriminant(self) == std::mem::discriminant(other)
    }

    /// Whether `self` and `other` occupy the same logical row slot even if
    /// in-place metadata (e.g. a live turn's step counts, active/last flags,
    /// or appended tool group members) changed. Keeping matching slots out of
    /// `ListState::splice` preserves measured heights and the reader's scroll
    /// anchor while new responses arrive.
    fn same_slot(&self, other: &Self) -> bool {
        match (self, other) {
            (Row::Item(a), Row::Item(b)) => a == b,
            (Row::ToolGroup { members: a }, Row::ToolGroup { members: b }) => {
                !a.is_empty() && a.first() == b.first()
            }
            (
                Row::Work {
                    turn_ix: a,
                    open: oa,
                    ..
                },
                Row::Work {
                    turn_ix: b,
                    open: ob,
                    ..
                },
            ) => a == b && oa == ob,
            (Row::WorkRollup { key: a, .. }, Row::WorkRollup { key: b, .. }) => a == b,
            (
                Row::WorkStep {
                    reasoning: ra,
                    tools: ta,
                    ..
                },
                Row::WorkStep {
                    reasoning: rb,
                    tools: tb,
                    ..
                },
            ) => {
                (ra.is_some() && ra == rb)
                    || (ra.is_none() && rb.is_none() && !ta.is_empty() && ta.first() == tb.first())
            }
            (Row::Pending, Row::Pending)
            | (Row::Waiting, Row::Waiting)
            | (Row::Limit, Row::Limit)
            | (Row::Worktree, Row::Worktree) => true,
            (Row::Card(a), Row::Card(b)) => a == b,
            (Row::TurnFooter { turn_ix: a }, Row::TurnFooter { turn_ix: b }) => a == b,
            (Row::Queued(a), Row::Queued(b)) => a == b,
            _ => false,
        }
    }
}

/// Stable identity for the row at the top of the viewport, used to keep a
/// scrolled-up reader in place across snapshot resyncs and row rebuilds.
#[derive(Clone, Debug, PartialEq, Eq)]
enum ScrollBookmark {
    Item(ItemId),
    TurnWork(loft_protocol::TurnId),
    TurnFooter(loft_protocol::TurnId),
    Row(usize),
}

/// Minimal virtual-list update between two timeline row slices.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RowSyncPlan {
    /// Ranges of old rows to replace, and how many new rows go in place of
    /// each, last range first (so earlier ones keep their indexes).
    splices: Vec<(std::ops::Range<usize>, usize)>,
    /// Indices in `new_rows` whose slot stayed in place but whose content
    /// changed (must be remeasured without losing their size hint or scroll
    /// anchor).
    remeasure: Vec<usize>,
    /// Row to scroll to when the row a scrolled-up reader was on is gone
    /// (folded away, say). One that is still there is spliced around instead,
    /// which keeps how far into it they had read.
    restore_row: Option<usize>,
}

/// Replace `old` rows with `new` ones, leaving the row `keep` (its old and new
/// index) in the list. A splice over the row at the top of the viewport would
/// send the reader to that row's start.
fn splices_around(
    old: std::ops::Range<usize>,
    new: std::ops::Range<usize>,
    keep: Option<(usize, usize)>,
) -> Vec<(std::ops::Range<usize>, usize)> {
    let mut splices = match keep {
        Some((was, now)) => vec![
            (was + 1..old.end, new.end - (now + 1)),
            (old.start..was, now - new.start),
        ],
        None => vec![(old, new.len())],
    };
    splices.retain(|(range, count)| !range.is_empty() || *count > 0);
    splices
}

fn plan_row_sync(
    old: &[Row],
    new: &[Row],
    was_following: bool,
    top_ix: usize,
    changed_row: Option<usize>,
    bookmark_row: impl FnOnce() -> Option<usize>,
) -> RowSyncPlan {
    let old_len = old.len();
    let new_len = new.len();
    let prefix = old
        .iter()
        .zip(new)
        .take_while(|(a, b)| a.same_slot(b))
        .count();
    let rem_old = old_len - prefix;
    let rem_new = new_len - prefix;
    let suffix = (0..rem_old.min(rem_new))
        .take_while(|&j| old[old_len - 1 - j].same_slot(&new[new_len - 1 - j]))
        .count();
    let old_mid_end = old_len - suffix;
    let new_mid = prefix..new_len - suffix;

    let mut remeasure = Vec::new();
    for i in 0..prefix {
        if old[i] != new[i] {
            remeasure.push(i);
        }
    }
    for j in 0..suffix {
        if old[old_len - 1 - j] != new[new_len - 1 - j] {
            remeasure.push(new_len - 1 - j);
        }
    }
    if let Some(row) = changed_row
        && !new_mid.contains(&row)
        && !remeasure.contains(&row)
    {
        remeasure.push(row);
    }

    let mut keep = None;
    let mut restore_row = None;
    if !was_following && (prefix..old_mid_end).contains(&top_ix) {
        let row = &old[top_ix];
        // The bookmark first: it names the item, and indexes may have moved.
        let now = bookmark_row().or_else(|| {
            new[new_mid.clone()]
                .iter()
                .position(|r| row.same_slot(r))
                .map(|off| prefix + off)
        });
        match now {
            Some(now) if new_mid.contains(&now) && row.same_kind(&new[now]) => {
                keep = Some((top_ix, now));
                if !remeasure.contains(&now) {
                    remeasure.push(now);
                }
            }
            Some(now) => restore_row = Some(now),
            None => restore_row = (new_len > 0 && prefix >= new_len).then(|| new_len - 1),
        }
    }

    RowSyncPlan {
        splices: splices_around(prefix..old_mid_end, new_mid, keep),
        remeasure,
        restore_row,
    }
}

/// How long a running turn must sit with nothing in progress before the
/// timeline says "Thinking…".
const PENDING_AFTER: Duration = Duration::from_millis(700);

/// One open thread: its mirrored model plus view-side state (display rows,
/// scroll list, markdown documents, expansion state).
pub struct ThreadState {
    pub id: ThreadId,
    pub model: Option<ThreadModel>,
    pub rows: Vec<Row>,
    pub scroller: Entity<MessageScrollerState>,
    pub markdown: HashMap<ItemId, Entity<TextViewState>>,
    /// The views agents drew (`show_ui`, ADR-0018): each one's page, and
    /// the watch kept on its height.
    views: HashMap<ItemId, (crate::view::Shown, gpui_kit::Subscription)>,
    /// Tool groups / reasoning items the user expanded or collapsed,
    /// keyed by their first item id. `true` = expanded.
    pub expanded: HashMap<ItemId, bool>,
    /// Reports asked for in this window (`/context`, `/usage`); not saved.
    pub cards: Vec<InfoCard>,
    /// Repaints while a turn runs (its elapsed time).
    ticker: Option<gpui_kit::Task<()>>,
    /// Items streamed into since they were last drawn, and whether to ask
    /// what paths they name; and the clock that draws them.
    streamed: HashMap<ItemId, bool>,
    streaming: Option<gpui_kit::Task<()>>,
    /// When an item last changed: "Thinking…" waits for a quiet moment so
    /// it doesn't blink between back-to-back tool calls.
    last_activity: Option<web_time::Instant>,
    /// A message to scroll to once the thread has loaded (a search hit).
    reveal: Option<ItemId>,
    /// Threads this one's agent started that are still running: their
    /// cards stay in view even under a folded "Worked for …".
    live_spawned: std::collections::HashSet<ThreadId>,
    /// Where your messages' rows were drawn this frame (row → bounds), and
    /// which of them were in view at the last paint (the turn map's lit
    /// ticks).
    pub drawn_messages:
        std::rc::Rc<std::cell::RefCell<HashMap<usize, gpui_kit::Bounds<gpui_kit::Pixels>>>>,
    pub visible_messages: std::rc::Rc<std::cell::RefCell<Vec<usize>>>,
    /// Turns from before turns kept their changes, asked for once (the
    /// daemon then keeps them on the turn).
    asked_changes: HashSet<loft_protocol::TurnId>,
    /// Turns whose "changed files" card is open (they start folded).
    pub open_diffs: HashSet<loft_protocol::TurnId>,
    store: WeakEntity<AppStore>,
    /// Earlier turns have been asked for and haven't come yet.
    loading_older: bool,
    /// Subagents whose whole run has been asked for (since the snapshot).
    steps_asked: HashSet<ItemId>,
    /// The daemon is on another computer (a browser, an SSH host): paths in
    /// replies are asked about rather than looked at.
    elsewhere: bool,
}

/// How close to the top of a thread's loaded turns the reader gets before
/// the turns before them are asked for, in rows.
const OLDER_WITHIN_ROWS: usize = 8;

impl ThreadState {
    fn new(id: ThreadId, store: WeakEntity<AppStore>, cx: &mut Context<Self>) -> Self {
        let scroller = cx.new(|cx| MessageScrollerState::new(0, cx));
        // Near the top of what is here: the turns before come in.
        cx.observe(&scroller, |this: &mut Self, scroller, cx| {
            if this.has_older()
                && !this.loading_older
                && scroller.read(cx).logical_scroll_top().item_ix < OLDER_WITHIN_ROWS
            {
                this.load_older(cx);
            }
        })
        .detach();
        Self {
            id,
            asked_changes: HashSet::new(),
            open_diffs: HashSet::new(),
            store,
            model: None,
            rows: Vec::new(),
            scroller,
            markdown: HashMap::new(),
            views: HashMap::new(),
            expanded: HashMap::new(),
            ticker: None,
            streamed: HashMap::new(),
            streaming: None,
            last_activity: None,
            cards: Vec::new(),
            reveal: None,
            live_spawned: Default::default(),
            drawn_messages: Default::default(),
            visible_messages: Default::default(),
            loading_older: false,
            steps_asked: HashSet::new(),
            elsewhere: false,
        }
    }

    /// Whether earlier turns are still to come (a long thread comes in
    /// part, its last turns first).
    pub fn has_older(&self) -> bool {
        self.model.as_ref().is_some_and(|m| m.older)
    }

    /// Ask for the turns before those here (once at a time).
    pub fn load_older(&mut self, cx: &mut Context<Self>) {
        let Some(ordinal) = self
            .model
            .as_ref()
            .filter(|m| m.older)
            .and_then(|m| m.first_ordinal())
        else {
            return;
        };
        if std::mem::replace(&mut self.loading_older, true) {
            return;
        }
        let body = Request::ThreadItems {
            thread_id: self.id.clone(),
            page: loft_protocol::ItemsPage::Before { ordinal },
        };
        self.fetch(body, cx, |this, result, cx| {
            this.loading_older = false;
            match result {
                Ok(Response::Items { items, older }) => this.take_older(items, older, cx),
                Ok(_) => {}
                Err(err) => tracing::warn!(err = %err.message, "earlier turns"),
            }
        });
    }

    /// Ask for everything subagent `of` did (its row only has its latest
    /// steps), once.
    pub fn load_steps(&mut self, of: &ItemId, cx: &mut Context<Self>) {
        if self.model.is_none() || !self.steps_asked.insert(of.clone()) {
            return;
        }
        let body = Request::ThreadItems {
            thread_id: self.id.clone(),
            page: loft_protocol::ItemsPage::Steps { of: of.clone() },
        };
        let of = of.clone();
        self.fetch(body, cx, move |this, result, cx| match result {
            Ok(Response::Items { items, .. }) => this.take_steps(items, cx),
            Ok(_) => {}
            Err(err) => {
                // Asked again the next time its tab is drawn.
                this.steps_asked.remove(&of);
                tracing::warn!(err = %err.message, "a subagent's steps");
            }
        });
    }

    /// Send `body` once the update this runs in is over (it may be the
    /// store's own, which can't be read until then).
    fn fetch(
        &mut self,
        body: Request,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, Result<Response, ErrorBody>, &mut Context<Self>) + 'static,
    ) {
        let (this, store) = (cx.entity().downgrade(), self.store.clone());
        cx.defer(move |cx| {
            let Some(store) = store.upgrade() else {
                return;
            };
            let _ = this.update(cx, |_, cx| request_in(&store, body, cx, then));
        });
    }

    /// Earlier turns came: they go in above, where the reader is stays put.
    fn take_older(&mut self, items: Vec<loft_protocol::Item>, older: bool, cx: &mut Context<Self>) {
        if self.model.is_none() {
            return;
        }
        self.merge_keeping_cards(items.clone());
        if let Some(model) = self.model.as_mut() {
            model.older = older;
        }
        for item in &items {
            self.sync_markdown(&item.id, &item.body, cx);
            self.sync_view(item, cx);
        }
        self.drawn_messages.borrow_mut().clear();
        self.visible_messages.borrow_mut().clear();
        let before = self.rows.len();
        self.rebuild_rows();
        let added = self.rows.len().saturating_sub(before);
        tracing::debug!(
            items = items.len(),
            rows = added,
            older,
            "earlier turns came"
        );
        self.scroller.update(cx, |s, cx| {
            s.prepend(added, cx);
        });
        // A message asked to be shown may be in what came.
        if let Some(id) = self.reveal.take() {
            match self.row_of_item(&id) {
                Some(row) => self.scroller.update(cx, |s, cx| {
                    tracing::debug!(row, "showing the message asked for");
                    s.scroll_to_item(row, cx);
                }),
                None => {
                    self.reveal = Some(id);
                    self.load_older(cx);
                }
            }
        }
        cx.notify();
    }

    /// Merge fetched items in. Reports sit before a given item (by index),
    /// so they are pinned to that item's place again after.
    fn merge_keeping_cards(&mut self, items: Vec<loft_protocol::Item>) {
        let Some(model) = self.model.as_mut() else {
            return;
        };
        let pins: Vec<Option<u64>> = self
            .cards
            .iter()
            .map(|card| model.items.get(card.after).map(|i| i.ordinal))
            .collect();
        model.merge(items);
        for (card, pin) in self.cards.iter_mut().zip(pins) {
            card.after = match pin {
                Some(ordinal) => model.items.partition_point(|i| i.ordinal < ordinal),
                None => model.items.len(),
            };
        }
    }

    /// A subagent's whole run came (for its tab).
    fn take_steps(&mut self, items: Vec<loft_protocol::Item>, cx: &mut Context<Self>) {
        if self.model.is_none() {
            return;
        }
        // Taken before the merge: it moves the indexes the rows hold.
        let top = self.scroller.read(cx).logical_scroll_top().item_ix;
        let bookmark = self.scroll_bookmark(top);
        self.merge_keeping_cards(items.clone());
        for item in &items {
            self.sync_markdown(&item.id, &item.body, cx);
            self.sync_view(item, cx);
        }
        tracing::debug!(items = items.len(), "a subagent's steps came");
        // Steps aren't timeline rows; their indexes moved, though.
        self.sync_rows_from(None, bookmark, cx);
        cx.notify();
    }

    /// Which of the threads this one started are running (from the store).
    pub fn set_live_spawned(
        &mut self,
        live: std::collections::HashSet<ThreadId>,
        cx: &mut Context<Self>,
    ) {
        if live == self.live_spawned {
            return;
        }
        self.live_spawned = live;
        if self.model.is_none() {
            return;
        }
        self.sync_rows(None, cx);
        let Some(model) = self.model.as_ref() else {
            return;
        };
        // Agent rows change size as their agents finish (a group folds).
        let agent_rows: Vec<usize> = self
            .rows
            .iter()
            .enumerate()
            .filter(|(_, r)| {
                matches!(r, Row::ToolGroup { members }
                    if members.iter().any(|&i| is_agent(&model.items[i])))
            })
            .map(|(ix, _)| ix)
            .collect();
        self.scroller.update(cx, |s, cx| {
            for row in agent_rows {
                s.remeasure_items(row..row + 1, cx);
            }
        });
        cx.notify();
    }

    /// Scroll to a message: now if it's loaded, else once it is.
    pub fn reveal(&mut self, id: ItemId, cx: &mut Context<Self>) {
        match self.row_of_item(&id) {
            Some(row) => self.scroller.update(cx, |s, cx| {
                s.scroll_to_item(row, cx);
            }),
            None if self.model.is_none() => self.reveal = Some(id),
            // In an earlier turn not here yet: bring turns in until it is.
            None if self.has_older() => {
                self.reveal = Some(id);
                self.load_older(cx);
            }
            None => {}
        }
    }

    pub fn toggle(&mut self, key: ItemId, default_open: bool, cx: &mut Context<Self>) {
        let open = self.expanded.get(&key).copied().unwrap_or(default_open);
        self.expanded.insert(key.clone(), !open);
        if let Some(row) = self.row_of_item(&key) {
            self.scroller.update(cx, |s, cx| {
                s.remeasure_items(row..row + 1, cx);
            });
        }
        cx.notify();
    }

    pub fn is_expanded(&self, key: &ItemId, default_open: bool) -> bool {
        self.expanded.get(key).copied().unwrap_or(default_open)
    }

    fn row_of_item(&self, id: &ItemId) -> Option<usize> {
        let model = self.model.as_ref()?;
        // Group and fold keys are an item's id, prefixed.
        let id =
            id.0.strip_prefix("group:")
                .or_else(|| id.0.strip_prefix("fold:"))
                .unwrap_or(&id.0);
        let mut ix = model.items.iter().position(|i| i.id.0 == id)?;
        // A subagent's step shows on its subagent's row.
        while let Some(parent) = &model.items[ix].parent_id {
            match model.items.iter().position(|i| &i.id == parent) {
                Some(p) => ix = p,
                None => break,
            }
        }
        self.rows.iter().position(|r| match r {
            Row::Item(i) => *i == ix,
            Row::ToolGroup { members } => members.contains(&ix),
            Row::WorkStep {
                reasoning, tools, ..
            } => *reasoning == Some(ix) || tools.contains(&ix),
            Row::WorkRollup { tools, .. } => tools.contains(&ix),
            Row::Work { .. }
            | Row::Pending
            | Row::Waiting
            | Row::TurnFooter { .. }
            | Row::Card(_)
            | Row::Limit
            | Row::Worktree
            | Row::Queued(_) => false,
        })
    }

    fn rebuild_rows(&mut self) -> Vec<Row> {
        let Some(model) = self.model.as_ref() else {
            return std::mem::take(&mut self.rows);
        };
        let mut rows = Vec::with_capacity(model.items.len());
        let items = &model.items;
        // Subagent activity lives in its own panel tab, not the main timeline.
        let top: Vec<usize> = (0..items.len())
            .filter(|&i| items[i].parent_id.is_none() && !is_noise(&items[i]))
            .collect();
        let mut k = 0;
        while k < top.len() {
            let turn_id = items[top[k]].turn_id.clone();
            let mut end = k + 1;
            while end < top.len() && turn_id.is_some() && items[top[end]].turn_id == turn_id {
                end += 1;
            }
            let run = &top[k..end];
            k = end;
            let turn_ix = turn_id
                .as_ref()
                .and_then(|id| model.turns.iter().position(|t| &t.id == id));
            let Some(turn_ix) = turn_ix else {
                push_runs(&mut rows, items, run);
                continue;
            };
            let turn = &model.turns[turn_ix];
            let done = turn.status.is_terminal();
            // Any cross-harness handoff divider + the prompt, then the work,
            // then (once done) the answer.
            let lead = run
                .iter()
                .take_while(|&&i| {
                    matches!(
                        items[i].body,
                        ItemBody::UserMessage { .. } | ItemBody::Handoff { .. }
                    )
                })
                .count();
            push_runs(&mut rows, items, &run[..lead]);
            let rest = &run[lead..];
            // A turn that ends on a notice and no reply (a compaction: what
            // it saved) has that for its answer.
            let closing_notice = rest
                .last()
                .is_some_and(|&i| matches!(items[i].body, ItemBody::Notice { .. }))
                .then(|| rest.len() - 1);
            let answer_at = done
                .then(|| {
                    rest.iter()
                        .rposition(|&i| matches!(items[i].body, ItemBody::AssistantMessage { .. }))
                        .or(closing_notice)
                })
                .flatten()
                .unwrap_or(rest.len());
            let is_error = |i: usize| matches!(items[i].body, ItemBody::Error { .. });
            let work: Vec<usize> = rest[..answer_at]
                .iter()
                .copied()
                .filter(|&i| !(done && is_error(i)))
                .collect();
            // A finished turn that only drew views has nothing to unfold.
            let only_views = done && work.iter().all(|&i| crate::view::is_view(&items[i]));
            let mut turn_open = true;
            let mut will_pend = false;
            if !done {
                // Between steps: say so, instead of looking stuck.
                // An agent working in the background isn't a step the
                // thread's own agent is on.
                let busy = work.iter().any(|&i| {
                    items[i].status == ItemStatus::InProgress
                        && !crate::items::in_background(&items[i])
                }) || model.open_requests().next().is_some();
                // Only once things have gone quiet: the gap between one tool
                // call ending and the next starting would flash it.
                let settled = work.is_empty()
                    || self
                        .last_activity
                        .is_none_or(|t| t.elapsed() >= PENDING_AFTER);
                will_pend = !busy && settled;
            }
            if only_views {
                push_runs(&mut rows, items, &work);
            } else if !done || !work.is_empty() {
                let key = if done {
                    ItemId(format!("work:{}", turn.id.0))
                } else {
                    ItemId(format!("work-live:{}", turn.id.0))
                };
                let open = self.expanded.get(&key).copied().unwrap_or(!done);
                turn_open = open;
                let units = build_work_units(items, &work);
                let stats = work_stats(items, &work, &units);
                rows.push(Row::Work {
                    turn_ix,
                    open,
                    stats,
                });
                if open {
                    push_work_rows(
                        &mut rows,
                        items,
                        &turn.id,
                        units,
                        !done,
                        will_pend,
                        &self.expanded,
                        |i| has_open_approval(model, &items[i]),
                    );
                } else {
                    let shown = shown_when_folded(items, &work, |i| {
                        (is_agent(&items[i]) && agent_running(&items[i], &self.live_spawned))
                            || has_open_approval(model, &items[i])
                    });
                    push_runs(&mut rows, items, &shown);
                }
            }
            if !done {
                if turn_open && will_pend {
                    rows.push(Row::Pending);
                }
                continue;
            }
            let visible: Vec<usize> = rest[..answer_at]
                .iter()
                .copied()
                .filter(|&i| is_error(i))
                .chain(rest[answer_at..].iter().copied())
                .collect();
            push_runs(&mut rows, items, &visible);
            rows.push(Row::TurnFooter { turn_ix });
        }
        if model.thread.is_waiting() {
            rows.push(Row::Waiting);
        }
        // Reports sit where they were asked: before the first row holding a
        // later item.
        for (ix, card) in self.cards.iter().enumerate() {
            let at = rows
                .iter()
                .position(|r| match r {
                    Row::Item(i) => *i >= card.after,
                    Row::ToolGroup { members } => members.first().is_some_and(|i| *i >= card.after),
                    Row::WorkStep {
                        reasoning, tools, ..
                    } => reasoning
                        .iter()
                        .chain(tools.iter())
                        .copied()
                        .min()
                        .is_some_and(|i| i >= card.after),
                    Row::WorkRollup { tools, .. } => {
                        tools.first().is_some_and(|i| *i >= card.after)
                    }
                    _ => false,
                })
                .unwrap_or(rows.len());
            rows.insert(at, Row::Card(ix));
        }
        if model.thread.limit.is_some() && model.running_turn().is_none() {
            rows.push(Row::Limit);
        }
        let released = matches!(
            model.thread.workspace,
            loft_protocol::ThreadWorkspace::Released { .. }
        );
        if (model.thread.landed || released)
            && model.running_turn().is_none()
            && model.thread.status != loft_protocol::ThreadStatus::Archived
            && !model.items.is_empty()
        {
            rows.push(Row::Worktree);
        }
        rows.extend(model.queue.iter().map(|m| Row::Queued(m.id)));
        std::mem::replace(&mut self.rows, rows)
    }

    /// Ask the agent for a report and show it as a card here.
    pub fn add_card(
        &mut self,
        kind: loft_protocol::AgentInfoKind,
        client: Option<loft_client::Client>,
        cx: &mut Context<Self>,
    ) {
        let after = self.model.as_ref().map_or(0, |m| m.items.len());
        self.cards.push(InfoCard {
            kind,
            after,
            state: CardState::Loading,
            open: true,
            week: false,
            filter: 0,
            model: 0,
            expanded: Vec::new(),
        });
        let ix = self.cards.len() - 1;
        self.sync_rows(None, cx);
        self.load_card(ix, client, cx);
        self.scroller.update(cx, |s, cx| s.scroll_to_end(cx));
    }

    /// (Re)load card `ix` from the agent.
    pub fn load_card(
        &mut self,
        ix: usize,
        client: Option<loft_client::Client>,
        cx: &mut Context<Self>,
    ) {
        let Some(card) = self.cards.get_mut(ix) else {
            return;
        };
        let Some(client) = client else {
            card.state = CardState::Failed("not connected to agentloftd".into());
            cx.notify();
            return;
        };
        card.state = CardState::Loading;
        let body = Request::AgentInfo {
            thread_id: self.id.clone(),
            kind: card.kind,
        };
        cx.spawn(async move |this, cx| {
            let state = match client.request(body).await {
                Ok(Response::AgentInfo { info }) => CardState::Ready(info),
                Ok(_) => CardState::Failed("unexpected answer".into()),
                Err(err) => CardState::Failed(err.message),
            };
            let _ = this.update(cx, |this, cx| {
                if let Some(card) = this.cards.get_mut(ix) {
                    card.state = state;
                }
                if let Some(row) = this.rows.iter().position(|r| *r == Row::Card(ix)) {
                    this.scroller.update(cx, |s, cx| {
                        s.remeasure_items(row..row + 1, cx);
                    });
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub fn remove_card(&mut self, ix: usize, cx: &mut Context<Self>) {
        if ix < self.cards.len() {
            self.cards.remove(ix);
            self.sync_rows(None, cx);
            cx.notify();
        }
    }

    /// Change how card `ix` is shown (its controls), then redraw it.
    pub fn card_ui(&mut self, ix: usize, f: impl FnOnce(&mut InfoCard), cx: &mut Context<Self>) {
        if let Some(card) = self.cards.get_mut(ix) {
            f(card);
            if let Some(row) = self.rows.iter().position(|r| *r == Row::Card(ix)) {
                self.scroller.update(cx, |s, cx| {
                    s.remeasure_items(row..row + 1, cx);
                });
            }
            cx.notify();
        }
    }

    /// Fold or unfold a card's details.
    pub fn toggle_card(&mut self, ix: usize, cx: &mut Context<Self>) {
        if let Some(card) = self.cards.get_mut(ix) {
            card.open = !card.open;
            if let Some(row) = self.rows.iter().position(|r| *r == Row::Card(ix)) {
                self.scroller.update(cx, |s, cx| {
                    s.remeasure_items(row..row + 1, cx);
                });
            }
            cx.notify();
        }
    }

    /// Fold or unfold a turn's work (finished or currently running).
    pub fn toggle_work(&mut self, turn: &loft_protocol::TurnId, cx: &mut Context<Self>) {
        let done = self
            .model
            .as_ref()
            .and_then(|m| m.turns.iter().find(|t| &t.id == turn))
            .is_none_or(|t| t.status.is_terminal());
        let key = if done {
            ItemId(format!("work:{}", turn.0))
        } else {
            ItemId(format!("work-live:{}", turn.0))
        };
        let open = self.expanded.get(&key).copied().unwrap_or(!done);
        self.expanded.insert(key, !open);
        self.sync_rows(None, cx);
        cx.notify();
    }

    /// Expand or collapse a rolling-window rollup of earlier steps.
    pub fn toggle_rollup(&mut self, key: ItemId, cx: &mut Context<Self>) {
        let open = self.expanded.get(&key).copied().unwrap_or(false);
        self.expanded.insert(key, !open);
        self.sync_rows(None, cx);
        cx.notify();
    }

    /// While a turn runs, repaint every second so "Working for 12s" ticks
    /// (and "Thinking…" shows once a pause has lasted).
    fn ensure_ticker(&mut self, cx: &mut Context<Self>) {
        let running = self
            .model
            .as_ref()
            .is_some_and(|m| m.running_turn().is_some());
        if !running || self.ticker.is_some() {
            return;
        }
        self.ticker = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let alive = this.update(cx, |t, cx| {
                    let running = t.model.as_ref().is_some_and(|m| m.running_turn().is_some());
                    t.sync_rows(None, cx);
                    cx.notify();
                    if !running {
                        t.ticker = None;
                    }
                    running
                });
                if !matches!(alive, Ok(true)) {
                    break;
                }
            }
        }));
    }

    /// Turns that ended before turns kept their changes: ask the daemon
    /// once, and it keeps them on the turn (the card shows on its update).
    fn fetch_turn_diffs(&mut self, cx: &mut Context<Self>) {
        let Some(model) = self.model.as_ref() else {
            return;
        };
        let wanted: Vec<_> = model
            .turns
            .iter()
            .filter(|t| t.status.is_terminal() && t.changes.is_none())
            .filter(|t| t.checkpoint_before.is_some() && t.checkpoint_after.is_some())
            .filter(|t| !self.asked_changes.contains(&t.id))
            .map(|t| t.id.clone())
            .collect();
        if wanted.is_empty() {
            return;
        }
        self.asked_changes.extend(wanted.iter().cloned());
        // This runs inside the store's own updates (snapshots, events), so
        // the requests go out once that update is over.
        let (this, store) = (cx.entity().downgrade(), self.store.clone());
        cx.defer(move |cx| {
            let Some(store) = store.upgrade() else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                for turn_id in wanted {
                    let body = Request::GetDiff {
                        thread_id: this.id.clone(),
                        scope: loft_protocol::DiffScope::Turn(turn_id),
                        from: None,
                    };
                    request_in(&store, body, cx, |_, _, _| {});
                }
            });
        });
    }

    /// The card under a turn changed height.
    fn remeasure_turn_footer(&mut self, turn_id: &loft_protocol::TurnId, cx: &mut Context<Self>) {
        let Some(model) = self.model.as_ref() else {
            return;
        };
        let Some(turn_ix) = model.turns.iter().position(|t| &t.id == turn_id) else {
            return;
        };
        if let Some(row) = self
            .rows
            .iter()
            .position(|r| matches!(r, Row::TurnFooter { turn_ix: ix } if *ix == turn_ix))
        {
            self.scroller
                .update(cx, |s, cx| s.remeasure_items(row..row + 1, cx));
        }
        cx.notify();
    }

    pub fn toggle_turn_diff(&mut self, turn_id: &loft_protocol::TurnId, cx: &mut Context<Self>) {
        if !self.open_diffs.remove(turn_id) {
            self.open_diffs.insert(turn_id.clone());
        }
        self.remeasure_turn_footer(turn_id, cx);
    }

    /// Capture a stable bookmark for the row at `row_ix` so scroll position
    /// can be restored after a snapshot resync or row rebuild.
    fn scroll_bookmark(&self, row_ix: usize) -> ScrollBookmark {
        let Some(model) = self.model.as_ref() else {
            return ScrollBookmark::Row(row_ix);
        };
        let item_id = |ix: usize| {
            model
                .items
                .get(ix)
                .map(|i| ScrollBookmark::Item(i.id.clone()))
        };
        match self.rows.get(row_ix) {
            Some(Row::Item(i)) => item_id(*i).unwrap_or(ScrollBookmark::Row(row_ix)),
            Some(Row::ToolGroup { members }) => members
                .first()
                .and_then(|i| item_id(*i))
                .unwrap_or(ScrollBookmark::Row(row_ix)),
            Some(Row::WorkStep {
                reasoning, tools, ..
            }) => reasoning
                .or_else(|| tools.first().copied())
                .and_then(item_id)
                .unwrap_or(ScrollBookmark::Row(row_ix)),
            Some(Row::WorkRollup { tools, .. }) => tools
                .first()
                .and_then(|i| item_id(*i))
                .unwrap_or(ScrollBookmark::Row(row_ix)),
            Some(Row::Work { turn_ix, .. }) => model
                .turns
                .get(*turn_ix)
                .map(|t| ScrollBookmark::TurnWork(t.id.clone()))
                .unwrap_or(ScrollBookmark::Row(row_ix)),
            Some(Row::TurnFooter { turn_ix }) => model
                .turns
                .get(*turn_ix)
                .map(|t| ScrollBookmark::TurnFooter(t.id.clone()))
                .unwrap_or(ScrollBookmark::Row(row_ix)),
            _ => ScrollBookmark::Row(row_ix),
        }
    }

    fn row_of_bookmark(&self, bookmark: &ScrollBookmark) -> Option<usize> {
        let model = self.model.as_ref()?;
        match bookmark {
            ScrollBookmark::Item(id) => self.row_of_item(id),
            ScrollBookmark::TurnWork(turn_id) => {
                let turn_ix = model.turns.iter().position(|t| &t.id == turn_id)?;
                self.rows
                    .iter()
                    .position(|r| matches!(r, Row::Work { turn_ix: ix, .. } if *ix == turn_ix))
            }
            ScrollBookmark::TurnFooter(turn_id) => {
                let turn_ix = model.turns.iter().position(|t| &t.id == turn_id)?;
                self.rows
                    .iter()
                    .position(|r| matches!(r, Row::TurnFooter { turn_ix: ix } if *ix == turn_ix))
            }
            ScrollBookmark::Row(ix) => {
                (!self.rows.is_empty()).then(|| (*ix).min(self.rows.len() - 1))
            }
        }
    }

    /// Rebuild rows and tell the virtual list what changed.
    fn sync_rows(&mut self, changed_item: Option<&ItemId>, cx: &mut Context<Self>) {
        let top = self.scroller.read(cx).logical_scroll_top().item_ix;
        let bookmark = self.scroll_bookmark(top);
        self.sync_rows_from(changed_item, bookmark, cx);
    }

    /// `sync_rows`, for a reader whose top row is `bookmark`.
    fn sync_rows_from(
        &mut self,
        changed_item: Option<&ItemId>,
        bookmark: ScrollBookmark,
        cx: &mut Context<Self>,
    ) {
        let was_following = self.scroller.read(cx).is_following_tail();
        let top_ix = self.scroller.read(cx).logical_scroll_top().item_ix;
        let old = self.rebuild_rows();
        self.ensure_ticker(cx);
        self.fetch_turn_diffs(cx);
        let changed_row = changed_item.and_then(|id| self.row_of_item(id));
        let plan = plan_row_sync(&old, &self.rows, was_following, top_ix, changed_row, || {
            // A bare index says nothing about where the row went.
            (!matches!(bookmark, ScrollBookmark::Row(_)))
                .then(|| self.row_of_bookmark(&bookmark))
                .flatten()
        });

        self.scroller.update(cx, |s, cx| {
            for (range, count) in plan.splices {
                s.splice(range, count, cx);
            }
            for row in plan.remeasure {
                s.remeasure_items(row..row + 1, cx);
            }
            if let Some(row) = plan.restore_row {
                s.scroll_to_item(row, cx);
            }
        });
    }

    fn apply_snapshot(&mut self, snapshot: Snapshot, cx: &mut Context<Self>) {
        let Some(model) = ThreadModel::from_snapshot(snapshot) else {
            return;
        };
        let preserve = (self.model.is_some()
            && self.reveal.is_none()
            && !self.scroller.read(cx).is_following_tail())
        .then(|| {
            let top = self.scroller.read(cx).logical_scroll_top().item_ix;
            (top, self.scroll_bookmark(top))
        });
        self.markdown.clear();
        // What was fetched besides went with the old model.
        self.steps_asked.clear();
        self.loading_older = false;
        // Views keep their state across a reconnect: only those whose item
        // is gone are dropped. Markdown documents are built lazily when rows
        // scroll into view (`ensure_markdown_for_row`) so opening long threads
        // never blocks the UI thread parsing hundreds of off-screen replies.
        self.views
            .retain(|id, _| model.items.iter().any(|i| &i.id == id));
        self.model = Some(model);
        let old = self.rebuild_rows();
        self.ensure_ticker(cx);
        self.fetch_turn_diffs(cx);
        let count = self.rows.len();
        let wanted = self.reveal.take();
        let reveal = wanted.as_ref().and_then(|id| self.row_of_item(id));
        let mut preserve_row = None;
        // The reader's row, when it is still there: where it was and is.
        let mut keep = None;
        if let Some(id) = wanted.filter(|_| reveal.is_none() && self.has_older()) {
            // In an earlier turn: bring turns in until it is here.
            self.reveal = Some(id);
            self.load_older(cx);
        } else if reveal.is_none()
            && let Some((old_ix, bookmark)) = preserve
        {
            match self.row_of_bookmark(&bookmark) {
                Some(row) => {
                    preserve_row = Some(row);
                    keep = old
                        .get(old_ix)
                        .is_some_and(|was| was.same_kind(&self.rows[row]))
                        .then_some((old_ix, row));
                }
                None => {
                    if let ScrollBookmark::Item(id) = bookmark
                        && self.has_older()
                    {
                        self.reveal = Some(id);
                        self.load_older(cx);
                        if count > 0 {
                            preserve_row = Some(0);
                        }
                    } else if count > 0 {
                        preserve_row = Some(old_ix.min(count - 1));
                    }
                }
            }
        }
        let target = reveal.or(preserve_row);
        self.scroller.update(cx, |s, cx| {
            if keep.is_some() && s.item_count() == old.len() {
                for (range, count) in splices_around(0..old.len(), 0..count, keep) {
                    s.splice(range, count, cx);
                }
                s.remeasure_items(0..count, cx);
                return;
            }
            s.reset(count, cx);
            match target {
                Some(row) => {
                    s.scroll_to_item(row, cx);
                }
                None => s.scroll_to_end(cx),
            }
        });
        cx.notify();
    }

    fn apply_event(&mut self, env: &loft_protocol::EventEnvelope, cx: &mut Context<Self>) {
        let Some(model) = self.model.as_mut() else {
            return;
        };
        let queued = model.queue.len();
        if !model.apply_event(env) {
            return;
        }
        // A message joined the queue: bring it into view.
        let joined = model.queue.len() > queued;
        let changed = match &env.event {
            Event::ItemUpserted { item } => {
                self.last_activity = Some(web_time::Instant::now());
                if self.markdown.contains_key(&item.id) || item.status == ItemStatus::InProgress {
                    self.sync_markdown(&item.id, &item.body, cx);
                }
                self.sync_view(item, cx);
                Some(item.id.clone())
            }
            Event::RequestOpened { request } | Event::RequestUpdated { request } => {
                request.item_id.clone()
            }
            _ => None,
        };
        self.sync_rows(changed.as_ref(), cx);
        if joined {
            self.scroller.update(cx, |s, cx| s.scroll_to_end(cx));
        }
        // A turn's changes came in: its card appears under it.
        if let Event::TurnUpdated { turn } = &env.event {
            self.remeasure_turn_footer(&turn.id, cx);
        }
        cx.notify();
    }

    fn apply_delta(&mut self, delta: &Delta, cx: &mut Context<Self>) {
        let Some(model) = self.model.as_mut() else {
            return;
        };
        if !model.apply_delta(delta) {
            return;
        }
        // The model has it at once; what is drawn follows a few chunks at a
        // time. A fast reply comes in hundreds of them a second, and each
        // one shown is the whole window laid out again.
        let paths = self.elsewhere && delta.text.contains('`');
        *self.streamed.entry(delta.item_id.clone()).or_default() |= paths;
        if self.streaming.is_some() {
            return;
        }
        self.show_streamed(cx);
        self.streaming = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(STREAM_EVERY).await;
                let more = this.update(cx, |this, cx| {
                    let more = !this.streamed.is_empty();
                    if more {
                        this.show_streamed(cx);
                    } else {
                        this.streaming = None;
                    }
                    more
                });
                if !matches!(more, Ok(true)) {
                    break;
                }
            }
        }));
    }

    /// Bring what is drawn up to what has been streamed.
    fn show_streamed(&mut self, cx: &mut Context<Self>) {
        for (id, paths) in std::mem::take(&mut self.streamed) {
            let Some(item) = self
                .model
                .as_ref()
                .and_then(|m| m.items.iter().find(|i| i.id == id))
            else {
                continue;
            };
            // Borrowed where it lies: a copy of the body for every chunk is
            // the whole of a reply (or of a command's output, megabytes of
            // it) over and over as it grows.
            if let ItemBody::AssistantMessage { text } = &item.body {
                // `set_text` appends incrementally when the new text extends
                // the old.
                Self::sync_markdown_text(&mut self.markdown, &id, text, cx);
                // A chunk that may close an inline code span, on a daemon
                // elsewhere: what is in it might be a file there.
                if paths {
                    let text = text.clone();
                    self.ask_which_are_files(&id, &text, cx);
                }
            }
            if let Some(row) = self.row_of_item(&id) {
                self.scroller.update(cx, |s, cx| {
                    s.remeasure_items(row..row + 1, cx);
                });
            }
        }
        cx.notify();
    }

    /// A view's page goes when its item stops being a view (the call was
    /// turned down after all). Pages are made as rows are drawn
    /// ([`crate::view::ensure`]).
    fn sync_view(&mut self, item: &loft_protocol::Item, _cx: &mut Context<Self>) {
        if !crate::view::is_view(item) {
            self.views.remove(&item.id);
        }
    }

    /// The page of the view in item `id`, once its row has been drawn.
    pub(crate) fn view(&self, id: &ItemId) -> Option<crate::view::Shown> {
        self.views.get(id).map(|(shown, _)| shown.clone())
    }

    /// The thread's last view, if it has one (dev hooks).
    pub(crate) fn last_view_item(&self) -> Option<ItemId> {
        let model = self.model.as_ref()?;
        model
            .items
            .iter()
            .rev()
            .find(|item| crate::view::is_view(item))
            .map(|item| item.id.clone())
    }

    /// Where one of the thread's views is drawn right now (dev hooks).
    pub(crate) fn a_view_bounds(&self, cx: &App) -> Option<gpui_kit::Bounds<gpui_kit::Pixels>> {
        self.views.values().find_map(|(shown, _)| shown.bounds(cx))
    }

    /// One of the thread's views that is a real page of the app's own (dev
    /// hooks).
    pub(crate) fn a_view_embed(&self) -> Option<Entity<crate::embed::EmbedView>> {
        self.views.values().find_map(|(shown, _)| match shown {
            crate::view::Shown::Embed(embed) => Some(embed.clone()),
            crate::view::Shown::Page(_) => None,
        })
    }

    /// Keep a view's page, and measure its row again whenever the page
    /// changes height.
    pub(crate) fn adopt_view(
        &mut self,
        id: ItemId,
        shown: crate::view::Shown,
        cx: &mut Context<Self>,
    ) {
        use crate::panel::page::PageResized;
        let item = id.clone();
        let resized = match &shown {
            crate::view::Shown::Page(page) => {
                cx.subscribe(page, move |this, _, _: &PageResized, cx| {
                    this.remeasure(&item, cx);
                    cx.notify();
                })
            }
            crate::view::Shown::Embed(embed) => {
                cx.subscribe(embed, move |this, _, _: &PageResized, cx| {
                    this.remeasure(&item, cx);
                    cx.notify();
                })
            }
        };
        self.views.insert(id, (shown, resized));
    }

    /// An item's row changed height by itself (a view's page grew):
    /// measure it again.
    pub(crate) fn remeasure(&mut self, id: &ItemId, cx: &mut Context<Self>) {
        if let Some(row) = self.row_of_item(id) {
            self.scroller.update(cx, |s, cx| {
                s.remeasure_items(row..row + 1, cx);
            });
        }
    }

    /// Cheap read-only check before calling [`Self::ensure_markdown_for_row`].
    pub(crate) fn needs_markdown_for_row(&self, row_ix: usize) -> bool {
        let (Some(model), Some(Row::Item(i))) = (self.model.as_ref(), self.rows.get(row_ix)) else {
            return false;
        };
        let Some(item) = model.items.get(*i) else {
            return false;
        };
        matches!(item.body, ItemBody::AssistantMessage { .. })
            && !self.markdown.contains_key(&item.id)
    }

    /// Lazily parse and cache the Markdown `TextViewState` for a visible row.
    pub(crate) fn ensure_markdown_for_row(&mut self, row_ix: usize, cx: &mut Context<Self>) {
        let Some(&Row::Item(i)) = self.rows.get(row_ix) else {
            return;
        };
        let Some((id, text)) = self
            .model
            .as_ref()
            .and_then(|m| m.items.get(i))
            .and_then(|item| match &item.body {
                ItemBody::AssistantMessage { text } if !self.markdown.contains_key(&item.id) => {
                    Some((item.id.clone(), text.clone()))
                }
                _ => None,
            })
        else {
            return;
        };
        Self::sync_markdown_text(&mut self.markdown, &id, &text, cx);
        if text.contains('`') {
            self.ask_which_are_files(&id, &text, cx);
        }
    }

    /// The Markdown document of item `ix`, a reply or a message of yours,
    /// made now if it has none yet (find in the conversation highlights
    /// in it, so it needs one even off screen).
    pub(crate) fn ensure_markdown_for_item(
        &mut self,
        ix: usize,
        cx: &mut Context<Self>,
    ) -> Option<Entity<TextViewState>> {
        let item = self.model.as_ref()?.items.get(ix)?;
        if let Some(md) = self.markdown.get(&item.id) {
            return Some(md.clone());
        }
        let (id, text, reply) = match &item.body {
            ItemBody::AssistantMessage { text } => (item.id.clone(), text.clone(), true),
            ItemBody::UserMessage { text, .. } => {
                let (text, _) = crate::thread_ref::split(text);
                (item.id.clone(), crate::items::user_markdown(&text), false)
            }
            _ => return None,
        };
        Self::sync_markdown_text(&mut self.markdown, &id, &text, cx);
        if reply && text.contains('`') {
            self.ask_which_are_files(&id, &text, cx);
        }
        self.markdown.get(&id).cloned()
    }

    /// Lazily parse Markdown for visible assistant messages of a subagent tab.
    pub(crate) fn ensure_markdown_for_parent(&mut self, parent: &ItemId, cx: &mut Context<Self>) {
        let missing: Vec<(ItemId, String)> = self
            .model
            .as_ref()
            .into_iter()
            .flat_map(|m| &m.items)
            .filter(|i| i.parent_id.as_ref() == Some(parent))
            .filter_map(|item| match &item.body {
                ItemBody::AssistantMessage { text } if !self.markdown.contains_key(&item.id) => {
                    Some((item.id.clone(), text.clone()))
                }
                _ => None,
            })
            .collect();
        for (id, text) in missing {
            Self::sync_markdown_text(&mut self.markdown, &id, &text, cx);
            if text.contains('`') {
                self.ask_which_are_files(&id, &text, cx);
            }
        }
    }

    /// Keep a markdown document per assistant message in sync with its text.
    fn sync_markdown(&mut self, id: &ItemId, body: &ItemBody, cx: &mut Context<Self>) {
        if let ItemBody::AssistantMessage { text } = body {
            Self::sync_markdown_text(&mut self.markdown, id, text, cx);
            self.ask_which_are_files(id, text, cx);
        }
    }

    /// On another computer (a browser, a window on an SSH host): ask its
    /// daemon which paths in the reply are files, so they link to them as
    /// they do on the desktop (`file_links`). The reply is read again once
    /// one is.
    fn ask_which_are_files(&mut self, id: &ItemId, text: &str, cx: &mut Context<Self>) {
        // (Not the store's to say here: it may be mid-update, with this
        // thread inside it.)
        if !self.elsewhere {
            return;
        }
        let Some(cwd) = self.model.as_ref().map(|m| m.thread.cwd.clone()) else {
            return;
        };
        let paths = crate::file_links::paths_to_ask(&self.id, text, &cwd);
        if paths.is_empty() {
            return;
        }
        let body = Request::FilesExist {
            paths: paths
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect(),
            thread_id: Some(self.id.clone()),
        };
        let item = id.clone();
        self.fetch(body, cx, move |this, result, cx| {
            let files = match result {
                Ok(Response::FilesExist { files }) => Some(files),
                _ => None,
            };
            if crate::file_links::record(&this.id, &paths, files.as_deref()) {
                this.read_again(&item, cx);
            }
        });
    }

    /// Parse a reply's Markdown again (what its paths are has changed).
    fn read_again(&mut self, item: &ItemId, cx: &mut Context<Self>) {
        let Some(text) = self.model.as_ref().and_then(|m| {
            m.items
                .iter()
                .find(|i| &i.id == item)
                .and_then(|i| match &i.body {
                    ItemBody::AssistantMessage { text } => Some(text.clone()),
                    _ => None,
                })
        }) else {
            return;
        };
        if let Some(md) = self.markdown.get(item) {
            let text = crate::items::sized_images(&text).into_owned();
            md.update(cx, |md, cx| {
                // Set to something else first: the same text is no change.
                md.set_text("", cx);
                md.set_text(&text, cx);
            });
        }
        cx.notify();
    }

    /// [`Self::sync_markdown`] for a reply's text, with only the documents
    /// borrowed (the text may be the model's own).
    fn sync_markdown_text(
        markdown: &mut HashMap<ItemId, Entity<TextViewState>>,
        id: &ItemId,
        text: &str,
        cx: &mut Context<Self>,
    ) {
        let text = &*crate::items::sized_images(text);
        match markdown.get(id) {
            Some(md) => md.update(cx, |md, cx| md.set_text(text, cx)),
            None => {
                let md = cx.new(|cx| TextViewState::markdown(text, cx).selectable(true));
                markdown.insert(id.clone(), md);
            }
        }
    }
}

/// A report from the agent shown in the timeline.
pub struct InfoCard {
    pub kind: loft_protocol::AgentInfoKind,
    /// Shown after the first `after` items.
    pub after: usize,
    pub state: CardState,
    /// Details unfolded.
    pub open: bool,
    /// Usage: the last week rather than the last day.
    pub week: bool,
    /// Usage: which kind of source to list (0 = all).
    pub filter: usize,
    /// Usage: the model the breakdown shows.
    pub model: usize,
    /// Context: sections unfolded (MCP tools, memory files, …).
    pub expanded: Vec<&'static str>,
}

pub enum CardState {
    Loading,
    Ready(serde_json::Value),
    Failed(String),
}

/// The operation name when a tool call is one of Agentloft's own MCP tools
/// (e.g. `mcp__agentloft__spawn_thread` → `Some("spawn_thread")`), including
/// legacy Kiro (`Other` / `@agentloft/<op>`) and Antigravity
/// (`Mcp_agentloft_<op>`) items recorded before ACP normalized them.
pub(crate) fn agentloft_mcp_op<'a>(tool: &'a str, title: &'a str) -> Option<&'a str> {
    let valid = |op: &'a str| (!op.is_empty() && !op.contains(' ')).then_some(op);
    if let Some((_, op)) = tool.split_once("agentloft__") {
        return valid(op);
    }
    if let Some(op) = tool
        .strip_prefix("mcp_agentloft_")
        .or_else(|| tool.strip_prefix("Mcp_agentloft_"))
    {
        return valid(op);
    }
    if tool == "Other"
        && let Some(op) = title.strip_prefix("@agentloft/")
    {
        return valid(op);
    }
    None
}

/// Whether a tool call is Agentloft's `spawn_thread` MCP tool.
pub(crate) fn is_spawn_thread(tool: &str, title: &str) -> bool {
    agentloft_mcp_op(tool, title) == Some("spawn_thread")
}

/// A subagent (Task/Agent call) or a thread the agent started
/// (`spawn_thread`): shown as an agent card.
pub(crate) fn is_agent(item: &loft_protocol::Item) -> bool {
    matches!(&item.body, ItemBody::ToolCall { tool_kind, tool, title, .. }
        if *tool_kind == loft_protocol::ToolKind::Subagent
            || is_spawn_thread(tool, title))
}

/// The thread id in a `spawn_thread` result (its JSON, or the text around it).
pub(crate) fn spawned_thread_id(output: &str) -> Option<ThreadId> {
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(output)
        && let Some(id) = v.get("thread_id").and_then(|v| v.as_str())
    {
        return Some(ThreadId(id.to_owned()));
    }
    let at = output.find("\"thread_id\"")?;
    let rest = &output[at + 11..];
    let start = rest.find('"')? + 1;
    let len = rest[start..].find('"')?;
    Some(ThreadId(rest[start..start + len].to_owned()))
}

/// Whether an agent card's agent is still at work.
pub(crate) fn agent_running(
    item: &loft_protocol::Item,
    live_spawned: &std::collections::HashSet<ThreadId>,
) -> bool {
    match &item.body {
        // Not `subagent_status(..).running`: that also works out what the
        // card says (a walk through the thread's items and several copies
        // of the agent's report), and this is asked of every agent of every
        // folded turn each time the rows are rebuilt.
        ItemBody::ToolCall {
            tool_kind: loft_protocol::ToolKind::Subagent,
            ..
        } => crate::items::subagent_running(item),
        ItemBody::ToolCall { output, .. } => {
            item.status == ItemStatus::InProgress
                || output
                    .as_deref()
                    .and_then(spawned_thread_id)
                    .is_some_and(|id| live_spawned.contains(&id))
        }
        _ => false,
    }
}

/// Left out of timelines: Claude's internal deferred-tool loading, and a
/// finished thought with nothing to show (just a blank row).
pub(crate) fn is_noise(item: &loft_protocol::Item) -> bool {
    match &item.body {
        ItemBody::ToolCall { tool, .. } => tool == "ToolSearch",
        ItemBody::Reasoning { text } => {
            text.trim().is_empty() && item.status != ItemStatus::InProgress
        }
        _ => false,
    }
}

/// Recent steps kept visible in the rolling window while a turn runs.
const ROLLING_WINDOW: usize = 3;
/// Minimum older completed steps before folding them into a rollup bar.
const MIN_ROLLUP_STEPS: usize = 2;

enum WorkUnit {
    Step {
        reasoning: Option<usize>,
        tools: Vec<usize>,
    },
    Other(Row),
}

fn is_step_tool(item: &loft_protocol::Item) -> bool {
    matches!(item.body, ItemBody::ToolCall { .. })
        && !is_agent(item)
        && !crate::ask::is_record(item)
        && !crate::view::is_view(item)
}

fn has_open_approval(model: &ThreadModel, item: &loft_protocol::Item) -> bool {
    model
        .request_for_item(&item.id)
        .is_some_and(|r| r.status == loft_protocol::RequestStatus::Open && !crate::ask::is_form(r))
}

/// Pair each thought with the tool calls it immediately triggers; leave steers,
/// interim notes, subagents, views and questions as standalone rows.
fn build_work_units(items: &[loft_protocol::Item], work: &[usize]) -> Vec<WorkUnit> {
    let mut units = Vec::new();
    let mut k = 0;
    while k < work.len() {
        let ix = work[k];
        if matches!(items[ix].body, ItemBody::Reasoning { .. }) {
            k += 1;
            let mut tools = Vec::new();
            while k < work.len() && is_step_tool(&items[work[k]]) {
                tools.push(work[k]);
                k += 1;
            }
            units.push(WorkUnit::Step {
                reasoning: Some(ix),
                tools,
            });
        } else if is_step_tool(&items[ix]) {
            let mut tools = Vec::new();
            while k < work.len() && is_step_tool(&items[work[k]]) {
                tools.push(work[k]);
                k += 1;
            }
            units.push(WorkUnit::Step {
                reasoning: None,
                tools,
            });
        } else if is_agent(&items[ix]) {
            let mut members = Vec::new();
            while k < work.len() && is_agent(&items[work[k]]) {
                members.push(work[k]);
                k += 1;
            }
            units.push(WorkUnit::Other(Row::ToolGroup { members }));
        } else {
            units.push(WorkUnit::Other(Row::Item(ix)));
            k += 1;
        }
    }
    units
}

fn work_stats(items: &[loft_protocol::Item], work: &[usize], units: &[WorkUnit]) -> WorkStats {
    use loft_protocol::ToolKind;
    let mut stats = WorkStats::default();
    for unit in units {
        match unit {
            WorkUnit::Step { .. } => stats.steps += 1,
            WorkUnit::Other(Row::Item(i))
                if !is_said(&items[*i]) && !crate::view::is_view(&items[*i]) =>
            {
                stats.steps += 1;
            }
            WorkUnit::Other(Row::ToolGroup { .. }) => stats.steps += 1,
            WorkUnit::Other(_) => {}
        }
    }
    for &i in work {
        if crate::ask::is_record(&items[i]) || crate::view::is_view(&items[i]) {
            continue;
        }
        if let ItemBody::ToolCall { tool_kind, .. } = &items[i].body {
            match tool_kind {
                ToolKind::FileRead => stats.reads += 1,
                ToolKind::FileChange => stats.edits += 1,
                ToolKind::Command => stats.commands += 1,
                ToolKind::Search => stats.searches += 1,
                ToolKind::WebFetch => stats.fetches += 1,
                ToolKind::Mcp => stats.mcp += 1,
                ToolKind::Subagent => stats.agents += 1,
                ToolKind::Todo | ToolKind::Other => stats.other += 1,
            }
        }
    }
    stats
}

/// Emit rows for a turn's `work`: paired `WorkStep`s on a timeline rail, with
/// older completed steps folded into a `WorkRollup` while the turn is running.
#[allow(clippy::too_many_arguments)]
fn push_work_rows(
    rows: &mut Vec<Row>,
    items: &[loft_protocol::Item],
    turn_id: &loft_protocol::TurnId,
    units: Vec<WorkUnit>,
    running: bool,
    pending: bool,
    expanded: &HashMap<ItemId, bool>,
    open_approval: impl Fn(usize) -> bool,
) {
    let step_in_progress = |reasoning: Option<usize>, tools: &[usize]| -> bool {
        reasoning.is_some_and(|i| items[i].status == ItemStatus::InProgress)
            || tools
                .iter()
                .any(|&i| items[i].status == ItemStatus::InProgress)
    };
    let step_has_approval = |tools: &[usize]| -> bool { tools.iter().any(|&i| open_approval(i)) };

    let any_in_progress = units.iter().any(|u| match u {
        WorkUnit::Step { reasoning, tools } => step_in_progress(*reasoning, tools),
        WorkUnit::Other(_) => false,
    });
    let last_step_ix = units
        .iter()
        .rposition(|u| matches!(u, WorkUnit::Step { .. }));

    let total_steps = units
        .iter()
        .filter(|u| matches!(u, WorkUnit::Step { .. }))
        .count();
    let keep_from = if running && total_steps >= ROLLING_WINDOW + MIN_ROLLUP_STEPS {
        let mut seen = 0usize;
        let target = total_steps - ROLLING_WINDOW;
        units
            .iter()
            .position(|u| {
                if matches!(u, WorkUnit::Step { .. }) {
                    if seen == target {
                        return true;
                    }
                    seen += 1;
                }
                false
            })
            .unwrap_or(0)
    } else {
        0
    };

    let make_step = |unit_ix: usize, reasoning: Option<usize>, tools: Vec<usize>| -> Row {
        let active = running
            && (step_in_progress(reasoning, &tools)
                || (!any_in_progress && !pending && last_step_ix == Some(unit_ix)));
        Row::WorkStep {
            reasoning,
            tools,
            active,
            first: false,
            last: false,
        }
    };

    let mut work_rows: Vec<Row> = Vec::with_capacity(units.len());
    let mut folded_run: Vec<(usize, Option<usize>, Vec<usize>)> = Vec::new();

    let flush_run = |run: &mut Vec<(usize, Option<usize>, Vec<usize>)>, out: &mut Vec<Row>| {
        if run.is_empty() {
            return;
        }
        if run.len() >= MIN_ROLLUP_STEPS {
            let first_item = run[0]
                .1
                .or_else(|| run[0].2.first().copied())
                .map(|i| items[i].id.0.as_str())
                .unwrap_or("0");
            let key = ItemId(format!("rollup:{}:{first_item}", turn_id.0));
            let is_open = expanded.get(&key).copied().unwrap_or(false);
            let rollup_tools: Vec<usize> = run
                .iter()
                .flat_map(|(_, _, tools)| tools.iter().copied())
                .collect();
            out.push(Row::WorkRollup {
                key,
                steps: run.len(),
                tools: rollup_tools,
                expanded: is_open,
            });
            if is_open {
                for (ix, reasoning, tools) in run.drain(..) {
                    out.push(make_step(ix, reasoning, tools));
                }
            } else {
                run.clear();
            }
        } else {
            for (ix, reasoning, tools) in run.drain(..) {
                out.push(make_step(ix, reasoning, tools));
            }
        }
    };

    for (unit_ix, unit) in units.into_iter().enumerate() {
        match unit {
            WorkUnit::Step { reasoning, tools }
                if unit_ix < keep_from
                    && !step_in_progress(reasoning, &tools)
                    && !step_has_approval(&tools) =>
            {
                folded_run.push((unit_ix, reasoning, tools));
            }
            WorkUnit::Step { reasoning, tools } => {
                flush_run(&mut folded_run, &mut work_rows);
                work_rows.push(make_step(unit_ix, reasoning, tools));
            }
            WorkUnit::Other(row) => {
                flush_run(&mut folded_run, &mut work_rows);
                work_rows.push(row);
            }
        }
    }
    flush_run(&mut folded_run, &mut work_rows);

    for i in 0..work_rows.len() {
        let prev_step = i > 0 && matches!(work_rows[i - 1], Row::WorkStep { .. });
        let next_step = i + 1 < work_rows.len() && matches!(work_rows[i + 1], Row::WorkStep { .. });
        if let Row::WorkStep { first, last, .. } = &mut work_rows[i] {
            *first = !prev_step;
            *last = !next_step;
        }
    }
    rows.extend(work_rows);
}

/// Rows for a list of top-level items: consecutive tool calls fold into
/// one group row; consecutive agents share an agents card.
pub(crate) fn push_runs(rows: &mut Vec<Row>, items: &[loft_protocol::Item], ixs: &[usize]) {
    let is_subagent = |i: usize| is_agent(&items[i]);
    // Questions, plans and views stand on their own, not in a tool group.
    let is_tool = |i: usize| is_step_tool(&items[i]);
    let mut k = 0;
    while k < ixs.len() {
        if is_tool(ixs[k]) {
            let mut members = Vec::new();
            while k < ixs.len() && is_tool(ixs[k]) {
                members.push(ixs[k]);
                k += 1;
            }
            rows.push(Row::ToolGroup { members });
        } else if is_subagent(ixs[k]) {
            let mut members = Vec::new();
            while k < ixs.len() && is_subagent(ixs[k]) {
                members.push(ixs[k]);
                k += 1;
            }
            rows.push(Row::ToolGroup { members });
        } else {
            rows.push(Row::Item(ixs[k]));
            k += 1;
        }
    }
}

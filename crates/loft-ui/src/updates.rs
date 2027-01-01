//! Newer releases of Agentloft: asking for them, saying so, and installing
//! one.
//!
//! One [`Updates`] serves the whole app, whichever windows are open. It asks
//! this computer's daemon (which asks GitHub) soon after launch and every
//! hour, and follows `[updates] mode`:
//!
//! - `notify`: a notification with what changed, and Update, Later, Skip;
//! - `auto`: the release is downloaded first, then offered the same way; if
//!   it is still waiting the next time Agentloft starts, it is installed
//!   right then;
//! - `off`: only when asked (Settings ▸ About, Check for Updates…).
//!
//! The daemon downloads and checks the file; the app replaces itself with it
//! (`loft_client::update`). A browser only says there is a newer version:
//! the update belongs to the computer Agentloft runs on.

use crate::spinner::Spinner;
use crate::store::{AppStore, request_in};
use crate::theme::Palette;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::notification::{Notification, NotificationType};
use gpui_kit::component::text::TextView;
use gpui_kit::component::{
    Disableable as _, Icon, IconName, Sizable as _, WindowExt as _, h_flex, v_flex,
};
use gpui_kit::{
    AnyElement, AnyWindowHandle, App, AppContext as _, Context, Entity, FontWeight, Global,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Task, WeakEntity, Window, div,
    prelude::FluentBuilder as _, px, relative,
};
use loft_config::{SettingValue, UpdateMode};
use loft_protocol::{AppUpdateInfo, ReleaseNotes, Request, Response};
use std::path::PathBuf;
use std::time::Duration;
use web_time::Instant;

const EVERY: Duration = Duration::from_secs(60 * 60);
/// A check that failed (no network yet) is made again after this.
const RETRY: Duration = Duration::from_secs(5 * 60);
/// "Later" is a day.
const LATER_MS: i64 = 24 * 60 * 60 * 1000;
/// An update waiting since last time is installed only this soon after
/// launch, before the user is in the middle of something.
const JUST_LAUNCHED: Duration = Duration::from_secs(20);
/// How often to look whether the agents are done.
#[cfg(not(target_arch = "wasm32"))]
const IDLE_CHECK: Duration = Duration::from_secs(10);

/// How often to ask the daemon for bytes downloaded so far.
const PROGRESS_POLL: Duration = Duration::from_millis(200);

// A browser never installs.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallStage {
    Preparing,
    Unpacking,
    Installing,
    Restarting,
}

// A browser never installs.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Phase {
    Idle,
    Checking,
    Downloading {
        /// Bytes written so far (`None` before the daemon reports progress).
        done: Option<u64>,
        /// Total expected size from the release metadata.
        total: Option<u64>,
        /// Installing right after download (user clicked Update now, or
        /// auto-install on launch), rather than a quiet background download.
        installing: bool,
    },
    /// Downloaded; installing waits for running agents to finish.
    Waiting(PathBuf),
    Installing(InstallStage),
}

struct ToastHandle {
    generation: u64,
    window: AnyWindowHandle,
}

/// What has to outlast a restart (`<home>/updates/state.json`).
#[derive(Debug, Default, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct Saved {
    /// The release an install was started for.
    installing: Option<String>,
    /// The user was told that install didn't take.
    told: bool,
    /// "Later" was chosen for this release, until then.
    later: Option<(String, i64)>,
}

pub struct Updates {
    store: WeakEntity<AppStore>,
    launched: Instant,
    pub info: Option<AppUpdateInfo>,
    pub error: Option<String>,
    pub phase: Phase,
    saved: Saved,
    /// `[updates]` as last read (at each check and change here): the
    /// sidebar asks on every frame.
    pub config: loft_config::UpdatesConfig,
    /// The release the notification was shown for (once per run, unless
    /// "Later" ran out).
    noticed: Option<String>,
    looping: bool,
    /// When a check last got an answer.
    checked: Option<Instant>,
    /// Polls `CheckAppUpdate` while a download runs so progress updates live.
    download_poll: Option<Task<()>>,
    /// The window currently showing [`ReleaseToast`], if still open.
    toast: Option<ToastHandle>,
    next_toast_generation: u64,
}

struct Shared(Entity<Updates>);
impl Global for Shared {}

/// What to do about a release, asked on every check.
#[derive(Debug, PartialEq, Eq)]
enum Step {
    Nothing,
    Notify,
    Download,
    /// It was downloaded last time: put it in now.
    InstallNow,
}

struct Situation<'a> {
    mode: UpdateMode,
    version: &'a str,
    skip: Option<&'a str>,
    saved: &'a Saved,
    now_ms: i64,
    noticed: bool,
    can_install: bool,
    downloaded: bool,
    just_launched: bool,
}

fn next_step(s: &Situation) -> Step {
    if s.mode == UpdateMode::Off || s.skip == Some(s.version) {
        return Step::Nothing;
    }
    if s.mode == UpdateMode::Auto && s.can_install {
        // One that was tried and didn't take isn't tried again by itself.
        let tried = s.saved.installing.as_deref() == Some(s.version);
        if s.downloaded && s.just_launched && !tried {
            return Step::InstallNow;
        }
        if !s.downloaded {
            return Step::Download;
        }
    }
    let later = s
        .saved
        .later
        .as_ref()
        .is_some_and(|(v, until)| v == s.version && s.now_ms < *until);
    if later || s.noticed {
        Step::Nothing
    } else {
        Step::Notify
    }
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// The shared updater.
pub fn shared(cx: &mut App) -> Entity<Updates> {
    if let Some(shared) = cx.try_global::<Shared>() {
        return shared.0.clone();
    }
    let updates = cx.new(|_| Updates {
        store: WeakEntity::new_invalid(),
        launched: Instant::now(),
        info: None,
        error: None,
        phase: Phase::Idle,
        saved: Saved::default(),
        config: Default::default(),
        noticed: None,
        looping: false,
        checked: None,
        download_poll: None,
        toast: None,
        next_toast_generation: 0,
    });
    cx.set_global(Shared(updates.clone()));
    updates
}

/// A window connected to this computer's daemon (or, in a browser, to the
/// one it shows): checks go through it from now on.
pub fn connected(store: WeakEntity<AppStore>, cx: &mut App) {
    shared(cx).update(cx, |u, cx| {
        if u.store.upgrade().is_none() {
            u.store = store;
        }
        u.start(cx);
    });
}

/// Whether a release waits that the user hasn't skipped (the dot on the
/// sidebar's settings button).
pub fn waiting(cx: &App) -> bool {
    cx.try_global::<Shared>().is_some_and(|s| {
        let u = s.0.read(cx);
        u.available().is_some() && !u.skipped()
    })
}

/// This copy can replace itself.
fn can_install() -> bool {
    #[cfg(not(target_arch = "wasm32"))]
    return loft_client::update::can_install();
    #[cfg(target_arch = "wasm32")]
    false
}

impl Updates {
    fn start(&mut self, cx: &mut Context<Self>) {
        if self.looping {
            return;
        }
        self.looping = true;
        cx.spawn(async move |this, cx| {
            // After the window has drawn and the agents were looked at.
            cx.background_executor().timer(Duration::from_secs(2)).await;
            loop {
                let up = this.update(cx, |u, cx| {
                    if u.saved == Saved::default() {
                        u.load(cx);
                    }
                    u.read_config(cx);
                    let due = u.checked.is_none_or(|at| at.elapsed() >= EVERY);
                    if due && u.config.mode() != UpdateMode::Off {
                        u.check(false, cx);
                    }
                });
                if up.is_err() {
                    return;
                }
                cx.background_executor().timer(RETRY).await;
            }
        })
        .detach();
    }

    fn store(&mut self, cx: &mut App) -> Option<Entity<AppStore>> {
        if let Some(store) = self.store.upgrade() {
            return Some(store);
        }
        // Its window was closed: another one's.
        let store = crate::windows::local_store(cx)?;
        self.store = store.downgrade();
        Some(store)
    }

    fn state_file(&self, cx: &App) -> Option<PathBuf> {
        let store = self.store.upgrade()?;
        Some(store.read(cx).paths().updates_dir().join("state.json"))
    }

    fn load(&mut self, cx: &App) {
        self.saved = self
            .state_file(cx)
            .and_then(|f| crate::host::read_to_string(&f).ok())
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
    }

    /// Best effort: a browser has nowhere to keep it but this page.
    fn save(&self, cx: &App) {
        if crate::host::IS_WEB {
            return;
        }
        if let Some(file) = self.state_file(cx)
            && let Ok(json) = serde_json::to_vec(&self.saved)
            && let Err(err) = crate::host::write(&file, &json)
        {
            tracing::warn!(%err, "couldn't save the update state");
        }
    }

    fn read_config(&mut self, cx: &App) {
        self.config = self
            .store
            .upgrade()
            .and_then(|s| crate::host::load_config(s.read(cx).paths()).ok())
            .unwrap_or_default()
            .updates;
    }

    /// The newer release is one the user skipped.
    fn skipped(&self) -> bool {
        self.available().is_some() && self.available() == self.config.skip.as_deref()
    }

    /// The newer release, if there is one.
    pub fn available(&self) -> Option<&str> {
        self.info
            .as_ref()
            .filter(|i| i.update_available)?
            .latest
            .as_deref()
    }

    /// Agentloft can install it itself.
    pub fn installable(&self) -> bool {
        can_install()
            && self
                .info
                .as_ref()
                .is_some_and(|i| i.download_size.is_some())
    }

    fn changed(&self, cx: &mut Context<Self>) {
        cx.notify();
        // Deferred: a window may be in the middle of its own update.
        cx.defer(|cx| {
            crate::windows::refresh_all(cx);
            crate::settings::refresh(cx);
        });
    }

    /// Ask whether there is a newer release; `asked`: the user did.
    pub fn check(&mut self, asked: bool, cx: &mut Context<Self>) {
        if self.phase != Phase::Idle {
            return;
        }
        let Some(store) = self.store(cx) else { return };
        self.phase = Phase::Checking;
        self.changed(cx);
        request_in(
            &store,
            Request::CheckAppUpdate { force: asked },
            cx,
            move |this, result, cx| {
                this.phase = Phase::Idle;
                match result {
                    Ok(Response::AppUpdate { update }) => {
                        this.error = None;
                        this.checked = Some(Instant::now());
                        this.info = Some(update);
                        this.after_install(cx);
                        if !asked {
                            let just_launched = this.launched.elapsed() < JUST_LAUNCHED;
                            this.follow(just_launched, cx);
                        }
                    }
                    Ok(_) => {}
                    Err(err) if asked => this.error = Some(err.message),
                    Err(err) => tracing::info!(err = %err.message, "no update check"),
                }
                this.changed(cx);
            },
        );
    }

    /// Say how an install started before this launch went.
    fn after_install(&mut self, cx: &mut Context<Self>) {
        let (Some(info), Some(tried)) = (&self.info, self.saved.installing.clone()) else {
            return;
        };
        if self.launched.elapsed() > JUST_LAUNCHED * 3 {
            return;
        }
        if info.current == tried {
            let notes = info.current_notes.clone();
            self.saved = Saved::default();
            self.save(cx);
            updated_toast(tried, notes, cx);
        } else if info.latest.as_deref() == Some(tried.as_str()) && !self.saved.told {
            // `installing` stays, so it isn't tried again by itself.
            let current = info.current.clone();
            self.saved.told = true;
            self.save(cx);
            self.fail(
                format!("Agentloft {tried} couldn't be installed. You still have {current}."),
                cx,
            );
        }
    }

    /// Do what the settings say about the release just found.
    fn follow(&mut self, just_launched: bool, cx: &mut Context<Self>) {
        let Some(version) = self.available().map(str::to_owned) else {
            return;
        };
        self.read_config(cx);
        let config = self.config.clone();
        let later_over = self
            .saved
            .later
            .as_ref()
            .is_some_and(|(_, t)| now_ms() >= *t);
        let step = next_step(&Situation {
            mode: config.mode(),
            version: &version,
            skip: config.skip.as_deref(),
            saved: &self.saved,
            now_ms: now_ms(),
            noticed: self.noticed.as_ref() == Some(&version) && !later_over,
            can_install: self.installable(),
            downloaded: self.info.as_ref().is_some_and(|i| i.downloaded),
            just_launched,
        });
        match step {
            Step::Nothing => {}
            Step::Notify => self.notify_release(cx),
            Step::Download => self.download(false, cx),
            Step::InstallNow => self.download(true, cx),
        }
    }

    fn notify_release(&mut self, cx: &mut Context<Self>) {
        let Some(version) = self.available().map(str::to_owned) else {
            return;
        };
        self.noticed = Some(version);
        self.saved.later = None;
        self.show_toast(cx);
    }

    fn show_toast(&mut self, cx: &mut Context<Self>) {
        let Some(target) = crate::windows::front(cx) else {
            return;
        };
        let prev = self.toast.as_ref().map(|t| t.window);
        self.next_toast_generation += 1;
        let generation = self.next_toast_generation;
        self.toast = Some(ToastHandle {
            generation,
            window: target,
        });
        cx.defer(move |cx| {
            if let Some(prev) = prev
                && prev != target
            {
                let _ = prev.update(cx, |_, window, cx| {
                    window.remove_notification::<ReleaseToast>(cx);
                });
            }
            let pushed = target.update(cx, |_, window, cx| {
                let updates = shared(cx);
                let view = cx.new(|cx| {
                    cx.observe(&updates, |_, _, cx| cx.notify()).detach();
                    UpdateToastView { updates }
                });
                let note = Notification::new()
                    .id::<ReleaseToast>()
                    .autohide(false)
                    .on_close(move |_, cx| {
                        cx.defer(move |cx| {
                            shared(cx).update(cx, |u, _| {
                                if u.toast.as_ref().is_some_and(|t| t.generation == generation) {
                                    u.toast = None;
                                }
                            });
                        });
                    })
                    .content(move |_, _, _| view.clone().into_any_element());
                window.push_notification(note, cx);
            });
            if pushed.is_err() {
                shared(cx).update(cx, |u, _| {
                    if u.toast.as_ref().is_some_and(|t| t.generation == generation) {
                        u.toast = None;
                    }
                });
            }
        });
    }

    /// Make sure the update toast is open in the front window (if it already
    /// is, keep it in place so it transitions cleanly without flickering).
    fn ensure_toast(&mut self, cx: &mut Context<Self>) {
        let front = crate::windows::front(cx);
        if self
            .toast
            .as_ref()
            .is_some_and(|t| front.is_none() || Some(t.window) == front)
        {
            return;
        }
        self.show_toast(cx);
    }

    fn close_toast(&mut self, cx: &mut Context<Self>) {
        self.toast = None;
        close_release_toast(cx);
    }

    fn poll_download(&mut self, store: Entity<AppStore>, cx: &mut Context<Self>) {
        let task = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(PROGRESS_POLL).await;
                let client = this
                    .update(cx, |this, cx| {
                        matches!(
                            this.phase,
                            Phase::Downloading { .. } | Phase::Installing(InstallStage::Preparing)
                        )
                        .then(|| store.read(cx).client())
                        .flatten()
                    })
                    .ok()
                    .flatten();
                let Some(client) = client else {
                    break;
                };
                if let Ok(Response::AppUpdate { update }) = client
                    .request(Request::CheckAppUpdate { force: false })
                    .await
                {
                    let keep_going = this.update(cx, |this, cx| match &mut this.phase {
                        Phase::Downloading { done, total, .. } => {
                            let next_done = update.downloaded_bytes;
                            let next_total = update.download_size.or(*total);
                            if *done != next_done || *total != next_total {
                                *done = next_done;
                                *total = next_total;
                                this.changed(cx);
                            }
                            true
                        }
                        Phase::Installing(InstallStage::Preparing) => {
                            if let Some(bytes) = update.downloaded_bytes {
                                this.phase = Phase::Downloading {
                                    done: Some(bytes),
                                    total: update.download_size,
                                    installing: true,
                                };
                                this.changed(cx);
                            }
                            true
                        }
                        _ => false,
                    });
                    if !matches!(keep_going, Ok(true)) {
                        break;
                    }
                }
            }
        });
        self.download_poll = Some(task);
    }

    /// Fetch the release (the daemon answers at once if it already has),
    /// then `install` it or offer it.
    fn download(&mut self, install: bool, cx: &mut Context<Self>) {
        let Some(version) = self.available().map(str::to_owned) else {
            return;
        };
        if self.phase != Phase::Idle {
            return;
        }
        let Some(store) = self.store(cx) else { return };
        let already_downloaded = self.info.as_ref().is_some_and(|i| i.downloaded);
        let total = self.info.as_ref().and_then(|i| i.download_size);
        self.phase = if install && already_downloaded {
            Phase::Installing(InstallStage::Preparing)
        } else {
            Phase::Downloading {
                done: None,
                total,
                installing: install,
            }
        };
        self.error = None;
        if install {
            self.ensure_toast(cx);
        }
        self.poll_download(store.clone(), cx);
        self.changed(cx);
        request_in(
            &store,
            Request::DownloadAppUpdate { version },
            cx,
            move |this, result, cx| {
                this.download_poll = None;
                let should_install = install
                    || matches!(
                        this.phase,
                        Phase::Downloading {
                            installing: true,
                            ..
                        } | Phase::Installing(_)
                    );
                match result {
                    Ok(Response::AppUpdateReady { path, .. }) => {
                        if let Some(info) = &mut this.info {
                            info.downloaded = true;
                            info.downloaded_bytes = None;
                        }
                        if should_install {
                            this.install(PathBuf::from(path), cx);
                        } else {
                            // Fetched just now, not last time: however
                            // quick that was, it is offered, not installed.
                            this.phase = Phase::Idle;
                            this.follow(false, cx);
                        }
                    }
                    Ok(_) => {
                        this.phase = Phase::Idle;
                    }
                    Err(err) if should_install => this.fail(err.message, cx),
                    // Tried again at the next check.
                    Err(err) => {
                        this.phase = Phase::Idle;
                        tracing::warn!(err = %err.message, "update not downloaded");
                        this.error = Some(err.message);
                    }
                }
                this.changed(cx);
            },
        );
    }

    /// The user wants it now.
    pub fn update_now(&mut self, cx: &mut Context<Self>) {
        if !self.installable() {
            self.close_toast(cx);
            if let Some(url) = self.info.as_ref().and_then(|i| i.url.clone()) {
                crate::file_links::open_outside(&url, cx);
            }
            return;
        }
        if let Phase::Downloading { installing, .. } = &mut self.phase {
            *installing = true;
            self.ensure_toast(cx);
            self.changed(cx);
            return;
        }
        self.download(true, cx);
    }

    pub fn later(&mut self, cx: &mut Context<Self>) {
        self.close_toast(cx);
        if let Some(version) = self.available().map(str::to_owned) {
            self.noticed = Some(version.clone());
            self.saved.later = Some((version, now_ms() + LATER_MS));
            self.save(cx);
        }
    }

    pub fn skip(&mut self, cx: &mut Context<Self>) {
        self.close_toast(cx);
        let Some(version) = self.available().map(str::to_owned) else {
            return;
        };
        self.set(&["updates", "skip"], SettingValue::Str(version), cx);
    }

    pub fn unskip(&mut self, cx: &mut Context<Self>) {
        self.set(&["updates", "skip"], SettingValue::Unset, cx);
    }

    pub fn set_mode(&mut self, mode: UpdateMode, cx: &mut Context<Self>) {
        let value = match mode {
            UpdateMode::Notify => SettingValue::Unset,
            UpdateMode::Auto => SettingValue::Str("auto".into()),
            UpdateMode::Off => SettingValue::Str("off".into()),
        };
        self.set(&["updates", "mode"], value, cx);
        match mode {
            UpdateMode::Off => self.close_toast(cx),
            _ => self.check(false, cx),
        }
    }

    fn set(&mut self, key: &[&str], value: SettingValue, cx: &mut Context<Self>) {
        if let Some(store) = self.store(cx) {
            let paths = store.read(cx).paths().clone();
            if let Err(err) = crate::host::write_setting(&paths, key, value) {
                self.error = Some(format!("Couldn't save: {err:#}"));
            }
            self.read_config(cx);
        }
        self.changed(cx);
    }

    /// Stop waiting for the agents (the download is kept).
    pub fn cancel(&mut self, cx: &mut Context<Self>) {
        if matches!(self.phase, Phase::Waiting(_)) {
            self.phase = Phase::Idle;
            self.close_toast(cx);
            self.changed(cx);
        }
    }

    fn fail(&mut self, message: String, cx: &mut Context<Self>) {
        tracing::warn!(%message, "update failed");
        self.download_poll = None;
        self.phase = Phase::Idle;
        self.error = Some(message.clone());
        self.close_toast(cx);
        self.changed(cx);
        in_front_window(cx, move |window, cx| {
            window.push_notification(
                Notification::new()
                    .title("Agentloft wasn't updated")
                    .message(message)
                    .with_type(NotificationType::Error),
                cx,
            );
        });
    }

    #[cfg(target_arch = "wasm32")]
    fn install(&mut self, _: PathBuf, _: &mut Context<Self>) {
        self.phase = Phase::Idle;
    }

    /// Put the downloaded release in place and restart. On Windows the
    /// daemon stops first, and that waits for the agents' work.
    #[cfg(not(target_arch = "wasm32"))]
    fn install(&mut self, file: PathBuf, cx: &mut Context<Self>) {
        if !loft_client::update::needs_idle_daemon() {
            self.replace(file, cx);
            return;
        }
        let Some(store) = self.store(cx) else {
            self.phase = Phase::Idle;
            return;
        };
        let was_waiting = matches!(self.phase, Phase::Waiting(_));
        if !was_waiting {
            self.phase = Phase::Installing(InstallStage::Preparing);
            self.ensure_toast(cx);
            self.changed(cx);
        }
        request_in(
            &store,
            Request::Shutdown {
                reason: loft_protocol::ShutdownReason::Upgrade,
            },
            cx,
            move |this, result, cx| match result {
                Ok(_) => this.replace(file, cx),
                Err(err) if err.code == loft_protocol::ErrorCode::Conflict => {
                    this.phase = Phase::Waiting(file);
                    if !was_waiting {
                        this.ensure_toast(cx);
                    }
                    this.changed(cx);
                    cx.spawn(async move |this, cx| {
                        cx.background_executor().timer(IDLE_CHECK).await;
                        let _ = this.update(cx, |this, cx| {
                            // Unless it was called off meanwhile.
                            if let Phase::Waiting(file) = this.phase.clone() {
                                this.install(file, cx);
                            }
                        });
                    })
                    .detach();
                }
                Err(err) => this.fail(err.message, cx),
            },
        );
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn replace(&mut self, file: PathBuf, cx: &mut Context<Self>) {
        self.phase = Phase::Installing(InstallStage::Installing);
        self.saved.installing = self.available().map(str::to_owned);
        self.saved.told = false;
        self.saved.later = None;
        self.save(cx);
        self.ensure_toast(cx);
        self.changed(cx);
        let (step_tx, mut step_rx) = tokio::sync::mpsc::unbounded_channel();
        let started = cx.background_executor().spawn(async move {
            let result = loft_client::update::start(&file, |step| {
                let _ = step_tx.send(step);
            });
            drop(step_tx);
            result
        });
        cx.spawn(async move |this, cx| {
            while let Some(step) = step_rx.recv().await {
                let stage = match step {
                    loft_client::update::InstallStep::Unpacking => InstallStage::Unpacking,
                    loft_client::update::InstallStep::Installing => InstallStage::Installing,
                    loft_client::update::InstallStep::Restarting => InstallStage::Restarting,
                };
                let _ = this.update(cx, |this, cx| {
                    this.phase = Phase::Installing(stage);
                    this.changed(cx);
                });
            }
            let result = started.await;
            let _ = this.update(cx, |this, cx| match result {
                Ok(()) => {
                    tracing::info!("installing an update; quitting");
                    cx.defer(|cx| cx.quit());
                }
                Err(err) => this.fail(format!("{err:#}"), cx),
            });
        })
        .detach();
    }
}

// -- what the user sees ------------------------------------------------------

struct ReleaseToast;

/// Run `f` in the workspace window in front (else any).
fn in_front_window(cx: &mut App, f: impl FnOnce(&mut Window, &mut App) + 'static) {
    cx.defer(move |cx| {
        if let Some(handle) = crate::windows::front(cx) {
            let _ = handle.update(cx, |_, window, cx| f(window, cx));
        }
    });
}

fn close_release_toast(cx: &mut App) {
    cx.defer(|cx| {
        for handle in crate::windows::all(cx) {
            let _ = handle.update(cx, |_, window, cx| {
                window.remove_notification::<ReleaseToast>(cx);
            });
        }
    });
}

fn format_size(bytes: u64) -> String {
    if bytes >= 1_000_000_000 {
        format!("{:.1} GB", bytes as f64 / 1_000_000_000.0)
    } else if bytes >= 100_000_000 {
        format!("{:.0} MB", bytes as f64 / 1_000_000.0)
    } else if bytes >= 1_000_000 {
        format!("{:.1} MB", bytes as f64 / 1_000_000.0)
    } else {
        format!("{} KB", (bytes / 1_000).max(1))
    }
}

/// Status caption, optional percentage, and optional fill fraction (0..=1)
/// for a download in progress.
fn download_progress(done: Option<u64>, total: Option<u64>) -> (String, Option<u32>, Option<f32>) {
    match (done, total) {
        (Some(done), Some(total)) if total > 0 && done >= total => {
            ("Verifying download…".to_owned(), Some(100), Some(1.0))
        }
        (Some(done), Some(total)) if total > 0 && done > 0 => {
            let frac = (done as f32 / total as f32).clamp(0.0, 1.0);
            let pct = (frac * 100.0).round() as u32;
            (
                format!(
                    "Downloading… {} / {}",
                    format_size(done),
                    format_size(total)
                ),
                Some(pct),
                Some(frac),
            )
        }
        (Some(done), _) if done > 0 => (format!("Downloading… {}", format_size(done)), None, None),
        (_, Some(total)) if total > 0 => {
            (format!("Downloading ({})…", format_size(total)), None, None)
        }
        _ => ("Downloading…".to_owned(), None, None),
    }
}

fn install_stage_progress(stage: InstallStage) -> (&'static str, Option<f32>) {
    match stage {
        InstallStage::Preparing => ("Preparing update…", None),
        InstallStage::Unpacking => ("Unpacking update…", None),
        InstallStage::Installing => ("Installing update… Agentloft will restart shortly.", None),
        InstallStage::Restarting => ("Restarting Agentloft…", Some(1.0)),
    }
}

/// Determinate (`Some(0..=1)`) or smoothly gliding indeterminate (`None`)
/// progress bar.
fn progress_bar(fraction: Option<f32>, p: &Palette) -> AnyElement {
    let accent = p.accent;
    let border = p.border;
    if let Some(frac) = fraction {
        return div()
            .w_full()
            .h(px(4.))
            .rounded_full()
            .bg(border)
            .overflow_hidden()
            .child(
                div()
                    .h_full()
                    .rounded_full()
                    .bg(accent)
                    .w(relative(frac.clamp(0.0, 1.0))),
            )
            .into_any_element();
    }
    crate::spinner::looping(Duration::from_millis(1400), move |at| {
        let span = 0.35_f32;
        let pos = 0.5 - 0.5 * (at * std::f32::consts::TAU).cos();
        let offset = pos * (1.0 - span);
        div()
            .relative()
            .w_full()
            .h(px(4.))
            .rounded_full()
            .bg(border)
            .overflow_hidden()
            .child(
                div()
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .left(relative(offset))
                    .w(relative(span))
                    .rounded_full()
                    .bg(accent),
            )
            .into_any_element()
    })
    .into_any_element()
}

/// The first few changes, as plain lines for the notification.
fn highlights(notes: &[ReleaseNotes], most: usize) -> (Vec<String>, usize) {
    let all: Vec<String> = notes
        .iter()
        .filter_map(|n| n.changes.as_deref())
        .flat_map(str::lines)
        .filter_map(|l| l.strip_prefix("- ").or_else(|| l.strip_prefix("* ")))
        .map(|l| l.replace("**", "").replace('`', "").trim().to_owned())
        .filter(|l| !l.is_empty())
        .collect();
    let more = all.len().saturating_sub(most);
    (all.into_iter().take(most).collect(), more)
}

/// What the main button does, in its words.
fn update_label(u: &Updates) -> &'static str {
    if !u.installable() {
        "Download"
    } else if u.info.as_ref().is_some_and(|i| i.downloaded) {
        "Restart to update"
    } else {
        "Update now"
    }
}

/// Reactive body of [`ReleaseToast`]: offers a newer release, then morphs
/// in-place into download/install progress (or waiting for agents) once
/// started, so clicking "Update now" gives immediate feedback.
struct UpdateToastView {
    updates: Entity<Updates>,
}

impl Render for UpdateToastView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::of(cx);
        let u = self.updates.read(cx);
        let version = u.available().map(str::to_owned);
        let updating_title = match &version {
            Some(v) => format!("Updating to Agentloft {v}"),
            None => "Updating Agentloft".to_owned(),
        };

        let (leading, title, body): (AnyElement, String, AnyElement) = match &u.phase {
            Phase::Downloading {
                done,
                total,
                installing: true,
            } => {
                let (caption, pct, fraction) = download_progress(*done, *total);
                let body = v_flex()
                    .pt_1p5()
                    .gap_1p5()
                    .child(progress_bar(fraction, &p))
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .gap_2()
                            .text_xs()
                            .text_color(p.muted_foreground)
                            .child(div().flex_1().min_w_0().truncate().child(caption))
                            .when_some(pct, |row, pct| row.child(format!("{pct}%"))),
                    )
                    .into_any_element();
                (
                    Spinner::new().small().color(p.accent).into_any_element(),
                    updating_title,
                    body,
                )
            }
            Phase::Installing(stage) => {
                let (caption, fraction) = install_stage_progress(*stage);
                let body = v_flex()
                    .pt_1p5()
                    .gap_1p5()
                    .child(progress_bar(fraction, &p))
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.muted_foreground)
                            .child(caption),
                    )
                    .into_any_element();
                (
                    Spinner::new().small().color(p.accent).into_any_element(),
                    updating_title,
                    body,
                )
            }
            Phase::Waiting(_) => {
                let updates = self.updates.clone();
                let body = v_flex()
                    .pt_1()
                    .gap_2()
                    .text_sm()
                    .text_color(p.muted_foreground)
                    .child("Agentloft restarts with the update once they're done.")
                    .child(
                        h_flex().child(
                            Button::new("update-cancel")
                                .small()
                                .outline()
                                .cursor_pointer()
                                .label("Not now")
                                .on_click(move |_, _, cx| {
                                    updates.update(cx, |u, cx| u.cancel(cx));
                                }),
                        ),
                    )
                    .into_any_element();
                (
                    Icon::new(IconName::Info)
                        .text_color(p.info)
                        .into_any_element(),
                    "Agents are working".to_owned(),
                    body,
                )
            }
            Phase::Idle | Phase::Checking | Phase::Downloading { .. } => {
                let notes = u.info.as_ref().map(|i| i.notes.as_slice()).unwrap_or(&[]);
                let (lines, more) = highlights(notes, 3);
                let label = update_label(u);
                let title = match &version {
                    Some(v) => format!("Agentloft {v} is available"),
                    None => "An update is available".to_owned(),
                };
                let mut buttons = h_flex().gap_1p5().pt_2().flex_wrap();
                if !crate::host::IS_WEB {
                    let updates = self.updates.clone();
                    buttons = buttons.child(
                        Button::new("update-now")
                            .small()
                            .primary()
                            .cursor_pointer()
                            .label(label)
                            .on_click(move |_, _, cx| {
                                updates.update(cx, |u, cx| u.update_now(cx));
                            }),
                    );
                }
                buttons = buttons.child(
                    Button::new("update-notes")
                        .small()
                        .outline()
                        .cursor_pointer()
                        .label("What's new")
                        .on_click(|_, window, cx| open_notes(window, cx)),
                );
                {
                    let updates = self.updates.clone();
                    buttons = buttons.child(
                        Button::new("update-later")
                            .small()
                            .ghost()
                            .cursor_pointer()
                            .label("Later")
                            .on_click(move |_, _, cx| {
                                updates.update(cx, |u, cx| u.later(cx));
                            }),
                    );
                }
                if !crate::host::IS_WEB {
                    let updates = self.updates.clone();
                    buttons = buttons.child(
                        Button::new("update-skip")
                            .small()
                            .ghost()
                            .cursor_pointer()
                            .label("Skip")
                            .tooltip("Don't offer this version again")
                            .on_click(move |_, _, cx| {
                                updates.update(cx, |u, cx| u.skip(cx));
                            }),
                    );
                }
                let body = v_flex()
                    .pt_1()
                    .gap_1()
                    .text_sm()
                    .text_color(p.muted_foreground)
                    .children(lines.into_iter().map(|line| {
                        h_flex()
                            .items_start()
                            .gap_1p5()
                            .child("•")
                            .child(div().flex_1().min_w_0().line_clamp(2).child(line))
                    }))
                    .when(more > 0, |d| d.child(format!("and {more} more")))
                    .when(crate::host::IS_WEB, |d| {
                        d.child(
                            "Update Agentloft on the computer it runs on, then reload this page.",
                        )
                    })
                    .child(buttons)
                    .into_any_element();
                (
                    Icon::new(IconName::Info)
                        .text_color(p.info)
                        .into_any_element(),
                    title,
                    body,
                )
            }
        };

        h_flex()
            .items_start()
            .gap_2p5()
            .w_full()
            .child(div().flex_none().mt(px(2.)).child(leading))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.foreground)
                            .child(title),
                    )
                    .child(body),
            )
    }
}

fn updated_toast(version: String, notes: Option<ReleaseNotes>, cx: &mut App) {
    in_front_window(cx, move |window, cx| {
        let mut note = Notification::new()
            .title(format!("Agentloft was updated to {version}"))
            .with_type(NotificationType::Success);
        if notes.as_ref().is_some_and(|n| n.changes.is_some()) {
            note = note.autohide(true).action(|_, _, cx| {
                Button::new("updated-notes")
                    .outline()
                    .cursor_pointer()
                    .label("What's new")
                    .on_click(cx.listener(|note, _, window, cx| {
                        note.dismiss(window, cx);
                        open_notes(window, cx);
                    }))
            });
        }
        window.push_notification(note, cx);
    });
}

/// "What's new": the changes in every release since this one (or, when up
/// to date, in this one), with the same choices as the notification.
pub fn open_notes(window: &mut Window, cx: &mut App) {
    let updates = shared(cx);
    let view = cx.new(|cx| {
        cx.observe(&updates, |_, _, cx| cx.notify()).detach();
        NotesView { updates }
    });
    window.open_dialog(cx, move |dialog, window, _| {
        let narrow = crate::theme::is_narrow(window);
        dialog
            .w(crate::theme::dialog_width(window, 560.))
            .p_0()
            .overflow_hidden()
            .margin_top(px(if narrow { 24. } else { 72. }))
            .close_button(false)
            .child(view.clone())
    });
}

struct NotesView {
    updates: Entity<Updates>,
}

fn release_section(n: &ReleaseNotes, p: &Palette) -> AnyElement {
    let url = n.url.clone();
    v_flex()
        .gap_1p5()
        .child(
            h_flex()
                .gap_2()
                .items_baseline()
                .child(
                    div()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(format!("Version {}", n.version)),
                )
                .when_some(n.date.clone(), |d, date| {
                    d.child(div().text_xs().text_color(p.muted_foreground).child(date))
                }),
        )
        .child(match &n.changes {
            Some(changes) => crate::items::code_blocks(TextView::markdown(
                SharedString::from(format!("release-{}", n.version)),
                changes.clone(),
            ))
            .selectable(true)
            .on_link_click(|url, _, _, cx| crate::file_links::open_outside(url, cx))
            .into_any_element(),
            None => div()
                .text_color(p.muted_foreground)
                .child("No notes for this version.")
                .into_any_element(),
        })
        .when_some(url, |d, url| {
            d.child(
                div()
                    .id(SharedString::from(format!("release-page-{}", n.version)))
                    .text_xs()
                    .text_color(p.accent)
                    .cursor_pointer()
                    .child("Release page")
                    .on_click(move |_, _, cx| crate::file_links::open_outside(&url, cx)),
            )
        })
        .into_any_element()
}

impl Render for NotesView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::of(cx);
        let u = self.updates.read(cx);
        let available = u.available().map(str::to_owned);
        let sections: Vec<AnyElement> = match &u.info {
            Some(i) if i.update_available => {
                i.notes.iter().map(|n| release_section(n, &p)).collect()
            }
            Some(i) => i
                .current_notes
                .iter()
                .map(|n| release_section(n, &p))
                .collect(),
            None => Vec::new(),
        };
        let busy = u.phase != Phase::Idle;
        let label = update_label(u);
        let title = match &available {
            Some(v) => format!("What's new in Agentloft {v}"),
            None => "What's new in Agentloft".to_owned(),
        };
        // Leaves room for the title and the buttons on a small screen.
        let tallest = (f32::from(window.viewport_size().height) - 260.).clamp(160., 460.);
        let act =
            |id: &'static str, label: &'static str, f: fn(&mut Updates, &mut Context<Updates>)| {
                let updates = self.updates.clone();
                Button::new(id)
                    .small()
                    .cursor_pointer()
                    .label(label)
                    .on_click(move |_, window, cx| {
                        window.close_dialog(cx);
                        updates.update(cx, f);
                    })
            };
        let mut buttons = h_flex()
            .gap_2()
            .px_5()
            .py_3()
            .justify_end()
            .flex_wrap()
            .border_t_1()
            .border_color(p.border);
        if available.is_some() && !busy {
            if !crate::host::IS_WEB {
                buttons =
                    buttons.child(act("notes-skip", "Skip this version", Updates::skip).ghost());
            }
            buttons = buttons.child(act("notes-later", "Later", Updates::later).outline());
            if !crate::host::IS_WEB {
                buttons = buttons.child(act("notes-update", label, Updates::update_now).primary());
            }
        } else {
            buttons = buttons.child(
                Button::new("notes-close")
                    .small()
                    .outline()
                    .cursor_pointer()
                    .label("Close")
                    .on_click(|_, window, cx| window.close_dialog(cx)),
            );
        }
        v_flex()
            .child(
                div()
                    .px_5()
                    .pt_4()
                    .pb_2()
                    .text_lg()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(title),
            )
            .child(
                v_flex()
                    .id("release-notes")
                    .max_h(px(tallest))
                    .overflow_y_scroll()
                    .px_5()
                    .pb_4()
                    .gap_4()
                    .text_sm()
                    .children(sections),
            )
            .child(buttons)
    }
}

// -- Settings ▸ About --------------------------------------------------------

/// The Updates rows' hint and controls: (hint, controls).
pub(crate) fn status(cx: &mut App) -> (String, AnyElement) {
    let updates = shared(cx);
    let u = updates.read(cx);
    let version = crate::brand::VERSION;
    let latest = u.available().map(str::to_owned);
    let skipped = u.skipped();
    let p = Palette::of(cx);
    let hint = match (&u.phase, &u.error, &u.info) {
        (Phase::Checking, ..) => "Checking for a newer version…".to_owned(),
        (Phase::Downloading { done, total, .. }, ..) => {
            let (caption, pct, _) = download_progress(*done, *total);
            match pct {
                Some(pct) if caption.starts_with("Downloading") => format!("{caption} ({pct}%)"),
                _ => caption,
            }
        }
        (Phase::Waiting(_), ..) => {
            "Agents are working. Agentloft restarts with the update once they're done.".to_owned()
        }
        (Phase::Installing(stage), ..) => install_stage_progress(*stage).0.to_owned(),
        (_, Some(err), _) => err.clone(),
        (_, _, Some(i)) if skipped => format!(
            "You skipped Agentloft {}. You have {}.",
            latest.as_deref().unwrap_or_default(),
            i.current
        ),
        (_, _, Some(i)) if i.update_available => format!(
            "Agentloft {} is available. You have {}.",
            latest.as_deref().unwrap_or_default(),
            i.current
        ),
        (_, _, Some(i)) if i.latest.is_some() => format!("You're up to date ({}).", i.current),
        _ => format!("You have {version}."),
    };
    let button = |id: &'static str, label: &'static str| {
        Button::new(id).small().cursor_pointer().label(label)
    };
    let mut row = h_flex().gap_2().items_center().flex_wrap();
    let has_notes = u.info.as_ref().is_some_and(|i| {
        i.update_available
            || i.current_notes
                .as_ref()
                .is_some_and(|n| n.changes.is_some())
    });
    if has_notes {
        row = row.child(
            button("app-notes", "What's new")
                .outline()
                .on_click(|_, window, cx| open_notes(window, cx)),
        );
    }
    if let Phase::Waiting(_) = u.phase {
        let updates = updates.clone();
        row = row.child(
            button("app-update-cancel", "Not now")
                .outline()
                .on_click(move |_, _, cx| updates.update(cx, |u, cx| u.cancel(cx))),
        );
        return (hint, row.into_any_element());
    }
    if let Phase::Downloading { done, total, .. } = u.phase {
        let (_, pct, fraction) = download_progress(done, total);
        row = row.child(
            h_flex()
                .gap_2()
                .items_center()
                .child(div().w(px(90.)).child(progress_bar(fraction, &p)))
                .when_some(pct, |r, pct| {
                    r.child(
                        div()
                            .text_xs()
                            .text_color(p.muted_foreground)
                            .child(format!("{pct}%")),
                    )
                }),
        );
        return (hint, row.into_any_element());
    }
    if let Phase::Installing(stage) = u.phase {
        let (_, fraction) = install_stage_progress(stage);
        row = row.child(
            h_flex()
                .gap_2()
                .items_center()
                .child(Spinner::new().xsmall().color(p.accent))
                .child(div().w(px(90.)).child(progress_bar(fraction, &p))),
        );
        return (hint, row.into_any_element());
    }
    let busy = u.phase != Phase::Idle;
    if latest.is_some() && !crate::host::IS_WEB {
        if skipped {
            let updates = updates.clone();
            row = row.child(
                button("app-unskip", "Don't skip")
                    .outline()
                    .on_click(move |_, _, cx| updates.update(cx, |u, cx| u.unskip(cx))),
            );
        }
        let updates = updates.clone();
        row = row.child(
            button("app-update", update_label(u))
                .primary()
                .loading(busy)
                .disabled(busy)
                .on_click(move |_, _, cx| updates.update(cx, |u, cx| u.update_now(cx))),
        );
    } else {
        let updates = updates.clone();
        row = row.child(
            button("check-app-update", "Check for updates")
                .outline()
                .loading(busy)
                .disabled(busy)
                .on_click(move |_, _, cx| updates.update(cx, |u, cx| u.check(true, cx))),
        );
    }
    (hint, row.into_any_element())
}

pub(crate) fn mode_label(mode: UpdateMode) -> &'static str {
    match mode {
        UpdateMode::Notify => "Notify me",
        UpdateMode::Auto => "Install automatically",
        UpdateMode::Off => "Don't check",
    }
}

/// What to do about new versions.
pub(crate) fn mode_picker(mode: UpdateMode) -> AnyElement {
    use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
    Button::new("update-mode")
        .small()
        .outline()
        .cursor_pointer()
        .label(mode_label(mode))
        .dropdown_menu(move |mut menu, _, _| {
            for choice in [UpdateMode::Notify, UpdateMode::Auto, UpdateMode::Off] {
                menu = menu.item(
                    PopupMenuItem::new(mode_label(choice))
                        .checked(choice == mode)
                        .on_click(move |_, _, cx| {
                            shared(cx).update(cx, |u, cx| u.set_mode(choice, cx))
                        }),
                );
            }
            menu
        })
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn situation(saved: &Saved) -> Situation<'_> {
        Situation {
            mode: UpdateMode::Notify,
            version: "2.0.0",
            skip: None,
            saved,
            now_ms: 1_000,
            noticed: false,
            can_install: true,
            downloaded: false,
            just_launched: true,
        }
    }

    #[test]
    fn a_release_is_offered_once_unless_put_off_or_skipped() {
        let none = Saved::default();
        assert_eq!(next_step(&situation(&none)), Step::Notify);
        let step = |f: fn(&mut Situation)| {
            let mut s = situation(&none);
            f(&mut s);
            next_step(&s)
        };
        assert_eq!(step(|s| s.noticed = true), Step::Nothing);
        assert_eq!(step(|s| s.mode = UpdateMode::Off), Step::Nothing);
        assert_eq!(step(|s| s.skip = Some("2.0.0")), Step::Nothing);
        // A later one than the skipped one is offered again.
        assert_eq!(step(|s| s.skip = Some("1.9.0")), Step::Notify);

        let later = Saved {
            later: Some(("2.0.0".into(), 2_000)),
            ..Saved::default()
        };
        let mut s = situation(&later);
        assert_eq!(next_step(&s), Step::Nothing);
        s.now_ms = 2_000;
        assert_eq!(next_step(&s), Step::Notify);
        s.now_ms = 1_000;
        s.version = "2.1.0";
        assert_eq!(next_step(&s), Step::Notify);
    }

    #[test]
    fn automatic_updates_download_then_install_at_the_next_start() {
        let none = Saved::default();
        let mut s = situation(&none);
        s.mode = UpdateMode::Auto;
        assert_eq!(next_step(&s), Step::Download);
        s.downloaded = true;
        assert_eq!(next_step(&s), Step::InstallNow);
        // Not in the middle of someone's work: offered instead.
        s.just_launched = false;
        assert_eq!(next_step(&s), Step::Notify);
        // One that didn't take isn't tried at every start.
        let tried = Saved {
            installing: Some("2.0.0".into()),
            ..Saved::default()
        };
        s.saved = &tried;
        s.just_launched = true;
        assert_eq!(next_step(&s), Step::Notify);
        // A copy that can't replace itself only says so.
        s.saved = &none;
        s.can_install = false;
        s.downloaded = false;
        assert_eq!(next_step(&s), Step::Notify);
    }

    #[test]
    fn the_notification_shows_the_first_changes() {
        let note = |changes: Option<&str>| ReleaseNotes {
            version: "2.0.0".into(),
            date: None,
            url: None,
            changes: changes.map(str::to_owned),
        };
        let notes = [
            note(Some("Intro\n- **Fast:** uses `x`\n  more\n* Two\n- Three")),
            note(None),
            note(Some("- Four")),
        ];
        let (lines, more) = highlights(&notes, 3);
        assert_eq!(lines, ["Fast: uses x", "Two", "Three"]);
        assert_eq!(more, 1);
    }

    #[test]
    fn download_progress_formats_bytes_and_stages() {
        assert_eq!(
            download_progress(None, None),
            ("Downloading…".into(), None, None)
        );
        assert_eq!(
            download_progress(None, Some(82_400_000)),
            ("Downloading (82.4 MB)…".into(), None, None)
        );
        let (caption, pct, frac) = download_progress(Some(41_200_000), Some(82_400_000));
        assert_eq!(caption, "Downloading… 41.2 MB / 82.4 MB");
        assert_eq!(pct, Some(50));
        assert!((frac.unwrap() - 0.5).abs() < 1e-5);
        assert_eq!(
            download_progress(Some(82_400_000), Some(82_400_000)),
            ("Verifying download…".into(), Some(100), Some(1.0))
        );
        assert_eq!(
            download_progress(Some(500_000), None),
            ("Downloading… 500 KB".into(), None, None)
        );
        assert_eq!(
            install_stage_progress(InstallStage::Restarting),
            ("Restarting Agentloft…", Some(1.0))
        );
    }
}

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

use crate::store::{AppStore, request_in};
use crate::theme::Palette;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::notification::{Notification, NotificationType};
use gpui_kit::component::text::TextView;
use gpui_kit::component::{Disableable as _, Sizable as _, WindowExt as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, FontWeight, Global, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, SharedString, StatefulInteractiveElement as _,
    Styled as _, WeakEntity, Window, div, prelude::FluentBuilder as _, px,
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

// A browser never installs.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Phase {
    Idle,
    Checking,
    Downloading,
    /// Downloaded; installing waits for running agents to finish.
    Waiting(PathBuf),
    Installing,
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
        release_toast(cx);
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
        self.phase = Phase::Downloading;
        self.error = None;
        self.changed(cx);
        request_in(
            &store,
            Request::DownloadAppUpdate { version },
            cx,
            move |this, result, cx| {
                this.phase = Phase::Idle;
                match result {
                    Ok(Response::AppUpdateReady { path, .. }) => {
                        if let Some(info) = &mut this.info {
                            info.downloaded = true;
                        }
                        if install {
                            this.install(PathBuf::from(path), cx);
                        } else {
                            // Fetched just now, not last time: however
                            // quick that was, it is offered, not installed.
                            this.follow(false, cx);
                        }
                    }
                    Ok(_) => {}
                    Err(err) if install => this.fail(err.message, cx),
                    // Tried again at the next check.
                    Err(err) => {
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
        close_release_toast(cx);
        if self.installable() {
            self.download(true, cx);
        } else if let Some(url) = self.info.as_ref().and_then(|i| i.url.clone()) {
            crate::file_links::open_outside(&url, cx);
        }
    }

    pub fn later(&mut self, cx: &mut Context<Self>) {
        close_release_toast(cx);
        if let Some(version) = self.available().map(str::to_owned) {
            self.noticed = Some(version.clone());
            self.saved.later = Some((version, now_ms() + LATER_MS));
            self.save(cx);
        }
    }

    pub fn skip(&mut self, cx: &mut Context<Self>) {
        close_release_toast(cx);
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
            UpdateMode::Off => close_release_toast(cx),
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
            self.changed(cx);
        }
    }

    fn fail(&mut self, message: String, cx: &mut Context<Self>) {
        tracing::warn!(%message, "update failed");
        self.phase = Phase::Idle;
        self.error = Some(message.clone());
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
    fn install(&mut self, _: PathBuf, _: &mut Context<Self>) {}

    /// Put the downloaded release in place and restart. On Windows the
    /// daemon stops first, and that waits for the agents' work.
    #[cfg(not(target_arch = "wasm32"))]
    fn install(&mut self, file: PathBuf, cx: &mut Context<Self>) {
        if !loft_client::update::needs_idle_daemon() {
            self.replace(file, cx);
            return;
        }
        let Some(store) = self.store(cx) else { return };
        let first = self.phase == Phase::Idle;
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
                    this.changed(cx);
                    if first {
                        waiting_toast(cx);
                    }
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
        self.phase = Phase::Installing;
        self.saved.installing = self.available().map(str::to_owned);
        self.saved.told = false;
        self.saved.later = None;
        self.save(cx);
        self.changed(cx);
        let started = cx
            .background_executor()
            .spawn(async move { loft_client::update::start(&file) });
        cx.spawn(async move |this, cx| {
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
#[cfg(not(target_arch = "wasm32"))]
struct WaitingToast;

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

fn release_toast(cx: &mut App) {
    in_front_window(cx, |window, cx| {
        let updates = shared(cx);
        let Some(version) = updates.read(cx).available().map(str::to_owned) else {
            return;
        };
        let note = Notification::new()
            .id::<ReleaseToast>()
            .title(format!("Agentloft {version} is available"))
            .with_type(NotificationType::Info)
            .autohide(false)
            .content(move |_, _, cx| {
                let p = Palette::of(cx);
                let u = updates.read(cx);
                let notes = u.info.as_ref().map(|i| i.notes.as_slice()).unwrap_or(&[]);
                let (lines, more) = highlights(notes, 3);
                let label = update_label(u);
                let mut buttons = h_flex().gap_1p5().pt_2().flex_wrap();
                if !crate::host::IS_WEB {
                    let updates = updates.clone();
                    buttons = buttons.child(
                        Button::new("update-now")
                            .small()
                            .primary()
                            .cursor_pointer()
                            .label(label)
                            .on_click(cx.listener(move |note, _, window, cx| {
                                note.dismiss(window, cx);
                                updates.update(cx, |u, cx| u.update_now(cx));
                            })),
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
                    let updates = updates.clone();
                    buttons = buttons.child(
                        Button::new("update-later")
                            .small()
                            .ghost()
                            .cursor_pointer()
                            .label("Later")
                            .on_click(cx.listener(move |note, _, window, cx| {
                                note.dismiss(window, cx);
                                updates.update(cx, |u, cx| u.later(cx));
                            })),
                    );
                }
                if !crate::host::IS_WEB {
                    let updates = updates.clone();
                    buttons = buttons.child(
                        Button::new("update-skip")
                            .small()
                            .ghost()
                            .cursor_pointer()
                            .label("Skip")
                            .tooltip("Don't offer this version again")
                            .on_click(cx.listener(move |note, _, window, cx| {
                                note.dismiss(window, cx);
                                updates.update(cx, |u, cx| u.skip(cx));
                            })),
                    );
                }
                v_flex()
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
                    .into_any_element()
            });
        window.push_notification(note, cx);
    });
}

#[cfg(not(target_arch = "wasm32"))]
fn waiting_toast(cx: &mut App) {
    in_front_window(cx, |window, cx| {
        let updates = shared(cx);
        window.push_notification(
            Notification::new()
                .id::<WaitingToast>()
                .title("Agents are working")
                .message("Agentloft restarts with the update once they're done.")
                .with_type(NotificationType::Info)
                .autohide(false)
                .action(move |_, _, cx| {
                    let updates = updates.clone();
                    Button::new("update-cancel")
                        .outline()
                        .cursor_pointer()
                        .label("Not now")
                        .on_click(cx.listener(move |note, _, window, cx| {
                            note.dismiss(window, cx);
                            updates.update(cx, |u, cx| u.cancel(cx));
                        }))
                }),
            cx,
        );
    });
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
    let hint = match (&u.phase, &u.error, &u.info) {
        (Phase::Checking, ..) => "Checking for a newer version…".to_owned(),
        (Phase::Downloading, ..) => {
            let mb = u.info.as_ref().and_then(|i| i.download_size).unwrap_or(0) / 1_000_000;
            format!("Downloading the update ({mb} MB)…")
        }
        (Phase::Waiting(_), ..) => {
            "Agents are working. Agentloft restarts with the update once they're done.".to_owned()
        }
        (Phase::Installing, ..) => "Installing. Agentloft will restart.".to_owned(),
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
}

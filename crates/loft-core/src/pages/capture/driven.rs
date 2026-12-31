//! What a page an agent drives asks for and logs, so that a tool's result
//! can say what an action set off (ADR-0017 §11): the requests still under
//! way, those that failed, and the console's messages.
//!
//! On from an agent's first plain tool call on the page until none came for
//! [`IDLE`]. It takes the page's `Network`, `Log` and `Console` domains,
//! none of which a page can tell are on. Uncaught errors come only with
//! `Runtime`, which a page can, so they stay with `console_start`.

use super::super::automation::Agent;
use super::super::cdp::Event;
use super::super::lock;
use super::network_model::cut;
use super::redaction::Redactor;
use super::{NetworkUse, PageCapture, console, network_off};
use loft_page_script::SCRIPT_TIMEOUT;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Off again once no agent used the page for this long.
const IDLE: Duration = Duration::from_secs(120);
/// Failed requests and console lines kept until they are told.
const KEPT: usize = 30;
const LINE: usize = 300;

/// A page's requests and messages while an agent drives it.
#[derive(Default)]
pub(in crate::pages) struct Driven {
    state: Mutex<State>,
    /// Held while the domains are turned on or off.
    switch: tokio::sync::Mutex<()>,
    /// Told when a request starts or ends.
    pub(in crate::pages) moved: tokio::sync::Notify,
}

#[derive(Default)]
struct State {
    on: bool,
    /// The agent's last command.
    used: Option<Instant>,
    seq: u64,
    open: HashMap<String, Open>,
    /// Requests (without their query) that a result once waited for in
    /// vain: long polls and the like, not waited for again.
    slow: HashSet<String>,
    failed: VecDeque<String>,
    console: VecDeque<(String, u32)>,
}

struct Open {
    seq: u64,
    method: String,
    /// As shown: credentials out.
    url: String,
    key: String,
    /// Not one to wait for (a stream, a beacon, the document itself).
    aside: bool,
}

fn used(network: &mut NetworkUse) -> &mut bool {
    &mut network.driven
}

fn without_query(url: &str) -> String {
    url.split(['?', '#']).next().unwrap_or_default().to_owned()
}

fn push<T>(list: &mut VecDeque<T>, item: T) {
    if list.len() >= KEPT {
        list.pop_front();
    }
    list.push_back(item);
}

impl Driven {
    pub(super) fn on(&self) -> bool {
        lock(&self.state).on
    }

    pub(super) fn observe(&self, event: &Event) {
        let params = &event.params;
        let id = || params["requestId"].as_str().unwrap_or_default().to_owned();
        let mut state = lock(&self.state);
        if !state.on {
            return;
        }
        match event.method.as_str() {
            "Network.requestWillBeSent" => {
                let url = params["request"]["url"].as_str().unwrap_or_default();
                if !url.starts_with("http") {
                    return;
                }
                let aside = matches!(
                    params["type"].as_str(),
                    Some("Document" | "EventSource" | "WebSocket" | "Ping" | "Media" | "Prefetch")
                );
                state.seq += 1;
                let open = Open {
                    seq: state.seq,
                    method: params["request"]["method"]
                        .as_str()
                        .unwrap_or("GET")
                        .to_owned(),
                    url: cut(&Redactor::default().url(url), LINE),
                    key: without_query(url),
                    aside,
                };
                state.open.insert(id(), open);
            }
            "Network.responseReceived" => {
                let status = params["response"]["status"].as_u64().unwrap_or_default();
                if status >= 400
                    && let Some(open) = state.open.get(&id())
                    && !open.key.ends_with("/favicon.ico")
                {
                    let line = format!("{} {} → {status}", open.method, open.url);
                    push(&mut state.failed, line);
                }
                return;
            }
            "Network.loadingFinished" => {
                state.open.remove(&id());
            }
            "Network.loadingFailed" => {
                if let Some(open) = state.open.remove(&id())
                    && params["canceled"] != true
                {
                    let why = params["blockedReason"]
                        .as_str()
                        .or_else(|| params["errorText"].as_str())
                        .unwrap_or("failed");
                    push(
                        &mut state.failed,
                        format!("{} {} → {why}", open.method, open.url),
                    );
                }
            }
            "Console.messageAdded" => {
                let message = &params["message"];
                state.said(&message["level"], &message["text"]);
                return;
            }
            "Log.entryAdded" => {
                let entry = &params["entry"];
                // Failed loads are among the requests.
                if entry["source"] != "network"
                    && matches!(entry["level"].as_str(), Some("error" | "warning"))
                {
                    state.said(&entry["level"], &entry["text"]);
                }
                return;
            }
            _ => return,
        }
        drop(state);
        self.moved.notify_waiters();
    }

    /// Where the page's requests stand: those made later have a higher number.
    pub(in crate::pages) fn mark(&self) -> u64 {
        lock(&self.state).seq
    }

    /// A new document: the old one's requests are nobody's any more.
    pub(in crate::pages) fn left(&self) {
        lock(&self.state).open.clear();
    }

    /// The requests made since `mark` that are still under way.
    pub(in crate::pages) fn pending(&self, mark: u64) -> Vec<String> {
        let state = lock(&self.state);
        state
            .open
            .values()
            .filter(|o| o.seq > mark && !o.aside && !state.slow.contains(&o.key))
            .map(|o| format!("{} {}", o.method, o.url))
            .collect()
    }

    /// Those still pending weren't worth the wait: not again.
    pub(in crate::pages) fn give_up(&self, mark: u64) {
        let mut state = lock(&self.state);
        let keys: Vec<String> = state
            .open
            .values()
            .filter(|o| o.seq > mark && !o.aside)
            .map(|o| o.key.clone())
            .collect();
        if state.slow.len() > 200 {
            state.slow.clear();
        }
        state.slow.extend(keys);
    }

    /// The failed requests and console messages not told yet, as lines.
    pub(in crate::pages) fn news(&self) -> Vec<String> {
        let mut state = lock(&self.state);
        let mut lines: Vec<String> = std::mem::take(&mut state.failed)
            .into_iter()
            .map(|line| format!("Failed request: {line}"))
            .collect();
        for (line, times) in std::mem::take(&mut state.console) {
            lines.push(if times > 1 {
                format!("Console {line} (×{times})")
            } else {
                format!("Console {line}")
            });
        }
        lines
    }
}

impl State {
    fn said(&mut self, level: &Value, text: &Value) {
        let text = cut(text.as_str().unwrap_or_default(), 4 * LINE);
        let text = Redactor::default().text(&text);
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        if text.is_empty() {
            return;
        }
        let line = format!("{}: {}", level.as_str().unwrap_or("log"), cut(&text, LINE));
        match self.console.back_mut() {
            Some((last, times)) if *last == line => *times += 1,
            _ => push(&mut self.console, (line, 1)),
        }
    }
}

impl Agent<'_> {
    /// The page's requests and messages, followed from now if they aren't.
    pub(in crate::pages) async fn driven(&self) -> std::sync::Arc<PageCapture> {
        let capture = self.captures();
        lock(&capture.driven.state).used = Some(Instant::now());
        if capture.driven.on() {
            return capture;
        }
        let switch = capture.driven.switch.lock().await;
        if self.network_on(&capture, used).await.is_err() {
            drop(switch);
            return capture;
        }
        lock(&capture.driven.state).on = true;
        for method in ["Log.enable", "Console.enable"] {
            let _ = self
                .send(method, json!({}), SCRIPT_TIMEOUT, "following the page")
                .await;
        }
        drop(switch);
        let (browser, page, state) = (self.browser.clone(), self.page.clone(), capture.clone());
        tokio::spawn(async move {
            loop {
                let idle = lock(&state.driven.state)
                    .used
                    .map_or(IDLE, |at| at.elapsed());
                if idle < IDLE {
                    tokio::time::sleep(IDLE - idle).await;
                    continue;
                }
                let _switch = state.driven.switch.lock().await;
                {
                    let mut driven = lock(&state.driven.state);
                    if driven.used.is_some_and(|at| at.elapsed() < IDLE) {
                        continue;
                    }
                    *driven = State::default();
                }
                network_off(&browser.cdp, &page.session, &state, used).await;
                let mut off = vec!["Console.disable"];
                if !console::running(&state) {
                    off.push("Log.disable");
                }
                for method in off {
                    let _ = browser
                        .cdp
                        .send(method, json!({}), Some(&page.session))
                        .await;
                }
                return;
            }
        });
        capture
    }
}

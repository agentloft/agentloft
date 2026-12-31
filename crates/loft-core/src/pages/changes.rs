//! What an agent's action changed on the page, told with the action's own
//! result, and repeat snapshots that say only what is new (ADR-0017 §11):
//! an agent that is told what its click did needs no snapshot to find out.
//!
//! Plain tool calls only ([`DriveOptions::tool`]): a script reads what it
//! wants itself, and mustn't wait after every step.
//!
//! - After an action the page is given time to settle: until nothing in it
//!   changed for [`QUIET`], the requests the action set off are answered,
//!   and a page it led to is loaded; at most [`MOST`].
//! - What is told is the outline of the whole page compared with the last
//!   one looked at, line by line: numbers of elements, the focus and a
//!   field's being filled don't make a line another one.
//! - Values of password fields are kept out of all of it, wherever the page
//!   shows them ([`Seen::hide`]).
//!
//! [`DriveOptions::tool`]: super::automation::DriveOptions::tool

use super::automation::{Agent, Mark};
use super::lock;
use loft_page_script::{
    BrowserCommand, BrowserError, Helper, MAX_SNAPSHOT_CHARS, PageSnapshot, format_lines,
    format_snapshot,
};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// The page has settled once nothing in it changed for this long.
const QUIET: Duration = Duration::from_millis(60);
/// How long a page that shows no change is watched for one: longer than the
/// pause after the last key at which search boxes ask for suggestions.
const LOOK: Duration = Duration::from_millis(350);
/// The same for the pointer, the wheel, a ticked box or a choice from a list:
/// nothing waits for more of those to come.
const LOOK_BRIEFLY: Duration = Duration::from_millis(150);
/// A page that changes on and on by itself is waited for this long.
const RESTLESS: Duration = Duration::from_secs(1);
/// The most the settling takes, a page load aside (it has its own limit).
const MOST: Duration = Duration::from_secs(3);
/// The most of a report's changed lines, in characters.
const MAX_REPORT: usize = 6_000;
/// The most of a new page's outline in a report.
const MAX_ARRIVAL: usize = 12_000;
/// A value shorter than this can't be told from ordinary text.
const MIN_SECRET: usize = 4;
const MAX_SECRETS: usize = 40;

/// What an agent has seen of a page.
#[derive(Default)]
pub(super) struct Seen {
    last: Mutex<Last>,
    secrets: Mutex<Vec<String>>,
}

#[derive(Default)]
struct Last {
    /// Which of the page's documents (`World::document`), once looked at.
    document: Option<u64>,
    lines: Vec<String>,
    url: String,
    title: String,
    focus: String,
    /// The lines of each snapshot given of this document, by its `within`.
    snapshots: HashMap<String, Vec<String>>,
}

/// Where things stood before an action.
pub(super) struct Before {
    mark: Mark,
    requests: u64,
    document: u64,
}

/// How settling ended.
#[derive(Default)]
struct Settled {
    /// What the page was still doing when the wait was over.
    busy: Option<String>,
}

/// How long to look for a change after a command, for those whose result
/// says what changed.
pub(super) fn look_after(command: &BrowserCommand) -> Option<Duration> {
    Some(match command {
        BrowserCommand::Click { .. }
        | BrowserCommand::Type { .. }
        | BrowserCommand::Paste { .. }
        | BrowserCommand::Press { .. }
        | BrowserCommand::Fill { checked: None, .. }
        | BrowserCommand::Drag { .. }
        | BrowserCommand::Dialog { .. }
        | BrowserCommand::Upload { .. } => LOOK,
        BrowserCommand::Scroll { .. }
        | BrowserCommand::Hover { .. }
        | BrowserCommand::Fill { .. }
        | BrowserCommand::Select { .. } => LOOK_BRIEFLY,
        BrowserCommand::Navigate { .. }
        | BrowserCommand::Back
        | BrowserCommand::Forward
        | BrowserCommand::Reload
        | BrowserCommand::WaitFor { .. } => Duration::ZERO,
        _ => return None,
    })
}

impl Seen {
    /// Remember what a secret field holds.
    pub(super) fn keep_secret(&self, value: &str) {
        let value = value.trim();
        if value.chars().count() < MIN_SECRET {
            return;
        }
        let mut secrets = lock(&self.secrets);
        if !secrets.iter().any(|s| s == value) {
            if secrets.len() >= MAX_SECRETS {
                secrets.remove(0);
            }
            secrets.push(value.to_owned());
            // The longest first, so that no part of one is left.
            secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
        }
    }

    /// `text` without the secret fields' values.
    pub(super) fn hide(&self, text: &str) -> String {
        let secrets = lock(&self.secrets);
        let mut out = text.to_owned();
        for secret in secrets.iter() {
            if out.contains(secret.as_str()) {
                out = without_word(&out, secret);
            }
        }
        out
    }

    /// The same for every text in `value`.
    pub(super) fn hide_in(&self, value: &mut Value) {
        if lock(&self.secrets).is_empty() {
            return;
        }
        match value {
            Value::String(text) => *text = self.hide(text),
            Value::Array(items) => items.iter_mut().for_each(|v| self.hide_in(v)),
            // A picture isn't text.
            Value::Object(map) => map
                .iter_mut()
                .filter(|(key, _)| key.as_str() != "data")
                .for_each(|(_, v)| self.hide_in(v)),
            _ => {}
        }
    }
}

/// `text` with `[hidden]` for each `secret` that isn't part of a longer word.
fn without_word(text: &str, secret: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(secret) {
        let (before, after) = (&rest[..at], &rest[at + secret.len()..]);
        let joined = |edge: Option<char>, own: Option<char>| {
            edge.is_some_and(char::is_alphanumeric) && own.is_some_and(char::is_alphanumeric)
        };
        let inside = joined(before.chars().next_back(), secret.chars().next())
            || joined(after.chars().next(), secret.chars().next_back());
        out.push_str(before);
        out.push_str(if inside { secret } else { "[hidden]" });
        rest = after;
    }
    out.push_str(rest);
    out
}

/// A line without what changes though its element is the same: its number,
/// the focus, whether a field is filled, a select's list of options.
fn bare(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(at) = rest.find("[ref=") {
        out.push_str(&rest[..at]);
        rest = match rest[at..].find("] ") {
            Some(end) => &rest[at + end + 2..],
            None => "",
        };
    }
    out.push_str(rest);
    for state in ["filled", "focused"] {
        for (with, without) in [
            (format!(", {state}"), ""),
            (format!("({state}, "), "("),
            (format!(" ({state})"), ""),
        ] {
            if out.contains(&with) {
                out = out.replace(&with, without);
            }
        }
    }
    // Which of several alike it is changes when another comes or goes.
    let mut parts: Vec<&str> = out.split(" nth=").collect();
    for part in parts.iter_mut().skip(1) {
        *part = part.trim_start_matches(|c: char| c.is_ascii_digit());
    }
    parts.concat()
}

fn without_options(line: &str) -> String {
    match (line.find(" options=["), line.rfind(']')) {
        (Some(from), Some(to)) if from < to => format!("{}{}", &line[..from], &line[to + 1..]),
        _ => line.to_owned(),
    }
}

/// The `[ref=N]`s of a line.
fn refs(line: &str) -> Vec<&str> {
    line.split("[ref=")
        .skip(1)
        .filter_map(|part| part.split(']').next())
        .collect()
}

/// What of `new` isn't in `old`, and the other way round.
#[derive(Debug, Default, PartialEq)]
struct Difference {
    added: Vec<String>,
    gone: Vec<String>,
    /// The same to read, but drawn anew: their old numbers are gone.
    redrawn: Vec<String>,
}

fn compare(old: &[String], new: &[String]) -> Difference {
    let mut left: HashMap<String, Vec<&String>> = HashMap::new();
    for line in old.iter().rev() {
        left.entry(bare(line)).or_default().push(line);
    }
    let known: HashSet<&str> = old.iter().flat_map(|line| refs(line)).collect();
    let mut difference = Difference::default();
    for line in new {
        match left.get_mut(&bare(line)).and_then(Vec::pop) {
            Some(before) => {
                if refs(before) != refs(line) {
                    difference.redrawn.push(without_options(line));
                }
            }
            // One seen before in another state needs no list of its options.
            None if refs(line).iter().any(|r| known.contains(r)) => {
                difference.added.push(without_options(line));
            }
            None => difference.added.push(line.clone()),
        }
    }
    // Told already as what it is now.
    let updated: HashSet<&str> = difference
        .added
        .iter()
        .flat_map(|line| refs(line))
        .collect();
    let mut unmatched: HashMap<&String, usize> = HashMap::new();
    for line in left.values().flatten() {
        *unmatched.entry(line).or_default() += 1;
    }
    let mut gone = Vec::new();
    for line in old {
        if let Some(count) = unmatched.get_mut(line).filter(|n| **n > 0) {
            *count -= 1;
            if !refs(line).iter().any(|r| updated.contains(r)) {
                gone.push(line.clone());
            }
        }
    }
    drop(updated);
    // A heading of the outline's own says nothing by itself.
    difference.added.retain(|line| line != "Over the page:");
    gone.retain(|line| line != "Over the page:");
    difference.gone = gone;
    difference
}

impl Difference {
    fn is_empty(&self) -> bool {
        self.added.is_empty() && self.gone.is_empty() && self.redrawn.is_empty()
    }

    fn len(&self) -> usize {
        self.added.len() + self.gone.len() + self.redrawn.len()
    }

    /// `+` new lines, `-` gone ones (the first words of a few), `~` redrawn.
    fn lines(&self, most: usize) -> Vec<String> {
        let mut out = Vec::new();
        let mut used = 0;
        for (sign, lines) in [("+", &self.added), ("~", &self.redrawn)] {
            for (i, line) in lines.iter().enumerate() {
                used += line.chars().count() + 3;
                if used > most {
                    out.push(format!(
                        "{sign} … and {} more lines (browser_snapshot shows them)",
                        lines.len() - i
                    ));
                    break;
                }
                out.push(format!("{sign} {line}"));
            }
        }
        // What went away says little: enough to know it by.
        const GONE: usize = 6;
        for line in self.gone.iter().take(GONE) {
            let line = bare(line);
            let mut short: String = line.chars().take(90).collect();
            if short.len() < line.len() {
                short.push('…');
            }
            out.push(format!("- {short}"));
        }
        if self.gone.len() > GONE {
            out.push(format!("- … and {} more lines", self.gone.len() - GONE));
        }
        out
    }
}

impl Agent<'_> {
    fn document(&self) -> u64 {
        self.driver.document()
    }

    fn held(&self) -> bool {
        self.driver.dialogs.held().is_some()
    }

    /// Before an action whose changes are told: follow the page's requests,
    /// know what it shows, and watch it.
    pub(super) async fn look_before(&self) -> Before {
        let capture = self.driven().await;
        let before = Before {
            mark: self.mark(),
            requests: capture.driven.mark(),
            document: self.document(),
        };
        if !self.held() {
            if lock(&self.driver.seen.last).document != Some(before.document) {
                let _ = self.look().await;
            }
            let _ = self.helper(Helper::Watch, json!({})).await;
        }
        before
    }

    /// Where things stand now, in the middle of a batch.
    pub(super) fn step_before(&self) -> Before {
        Before {
            mark: self.mark(),
            requests: self.captures().driven.mark(),
            document: self.document(),
        }
    }

    /// The page's outline, `within` if given, kept as what was last seen
    /// when it is of all of it.
    async fn read(&self, within: Option<&str>) -> Result<PageSnapshot, BrowserError> {
        let document = self.document();
        let mut snapshot = self.outlined(within).await?;
        for secret in std::mem::take(&mut snapshot.secrets) {
            self.driver.seen.keep_secret(&secret);
        }
        if within == Some("page") {
            let mut last = lock(&self.driver.seen.last);
            if last.document != Some(document) {
                last.snapshots.clear();
            }
            last.document = Some(document);
            last.lines = format_lines(&snapshot);
            last.url.clone_from(&snapshot.url);
            last.title.clone_from(&snapshot.title);
            last.focus.clone_from(&snapshot.focus);
        }
        Ok(snapshot)
    }

    async fn look(&self) -> Result<(), BrowserError> {
        self.read(Some("page")).await.map(drop)
    }

    /// Wait for the page to settle after an action ([`MOST`] at most);
    /// `look`: how long to look for a first change.
    async fn settle_down(&self, before: &Before, look: Duration) -> Settled {
        let capture = self.captures();
        let start = Instant::now();
        let mut settled = Settled::default();
        // The load looked after already, and since when one was asked for.
        let mut loaded = before.mark;
        let mut asked: Option<Instant> = None;
        // Something came in a moment ago: what it changes is yet to show.
        let mut answered = false;
        while !self.held() && !self.closed() {
            let moved = capture.driven.moved.notified();
            tokio::pin!(moved);
            moved.as_mut().enable();
            if self.load_began(loaded) {
                let now = self.mark();
                let _ = self.wait_for_load(loaded, "the new page").await;
                loaded = now;
                let _ = self.helper(Helper::Watch, json!({})).await;
                answered = true;
            } else if self.load_asked(loaded)
                && asked.get_or_insert_with(Instant::now).elapsed() < Duration::from_millis(500)
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
                continue;
            }
            let left = MOST.saturating_sub(start.elapsed());
            let looked = look.saturating_sub(start.elapsed());
            let asked = self
                .helper(
                    Helper::Settle,
                    json!({
                        "quiet": QUIET.as_millis() as u64,
                        "look": (if answered { looked.max(QUIET) } else { looked }).as_millis() as u64,
                        "most": left.min(RESTLESS).as_millis() as u64,
                    }),
                )
                .await;
            answered = false;
            // Unanswered: a dialog, or the page is on its way elsewhere.
            let Ok(state) = asked else {
                if start.elapsed() >= MOST {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
                continue;
            };
            if state["fresh"] == true {
                let _ = self.helper(Helper::Watch, json!({})).await;
            }
            if self.load_began(loaded) {
                continue;
            }
            let pending = capture.driven.pending(before.requests);
            let over = start.elapsed() >= MOST;
            if pending.is_empty() {
                if state["quiet"] == false {
                    settled.busy = Some("the page keeps changing".into());
                }
                break;
            }
            if over {
                capture.driven.give_up(before.requests);
                let more = pending.len().saturating_sub(3);
                settled.busy = Some(format!(
                    "waiting for {}{}",
                    pending[..pending.len().min(3)].join(", "),
                    if more > 0 {
                        format!(" and {more} more")
                    } else {
                        String::new()
                    }
                ));
                break;
            }
            let left = MOST.saturating_sub(start.elapsed());
            let _ = tokio::time::timeout(left.min(Duration::from_millis(250)), moved).await;
            answered = true;
        }
        settled
    }

    /// Between two steps of a batch: what the step set off, without looking
    /// for what may come of it later.
    pub(super) async fn settle_between(&self, before: &Before) {
        self.settle_down(before, Duration::ZERO).await;
    }

    /// The action's result with `changes`: what became of the page.
    pub(super) async fn with_changes(
        &self,
        before: &Before,
        look: Duration,
        mut result: Value,
    ) -> Value {
        let settled = self.settle_down(before, look).await;
        self.forget_owed();
        let mut lines = Vec::new();
        if self.held() {
            // The result says so; the page answers nothing until then.
        } else if self.document() != before.document
            || lock(&self.driver.seen.last).document != Some(before.document)
        {
            match self.arrival().await {
                Ok(outline) => lines.push(outline),
                Err(err) => lines.push(format!("The new page couldn't be read yet ({err}).")),
            }
        } else {
            let (old, url, title, focus) = {
                let mut last = lock(&self.driver.seen.last);
                (
                    std::mem::take(&mut last.lines),
                    last.url.clone(),
                    last.title.clone(),
                    last.focus.clone(),
                )
            };
            match self.look().await {
                Err(err) => lines.push(format!("The page couldn't be read ({err}).")),
                Ok(()) => {
                    let last = lock(&self.driver.seen.last);
                    if last.url != url {
                        lines.push(format!("URL: {}", last.url));
                    }
                    if last.title != title {
                        lines.push(format!("Title: {}", last.title));
                    }
                    if last.focus != focus {
                        let focus = if last.focus.is_empty() {
                            "nothing"
                        } else {
                            &last.focus
                        };
                        lines.push(format!("Focus: {focus}"));
                    }
                    let difference = compare(&old, &last.lines);
                    lines.extend(difference.lines(MAX_REPORT));
                    if lines.is_empty() {
                        lines.push("Nothing changed on the page.".into());
                    }
                }
            }
        }
        if let Some(busy) = settled.busy {
            lines.push(format!(
                "Still busy: {busy}. What comes of it isn't shown here."
            ));
        }
        lines.extend(self.captures().driven.news());
        if !self.held() {
            let last = lock(&self.driver.seen.last);
            result["url"] = json!(last.url);
            result["title"] = json!(last.title);
        }
        result["changes"] = json!(lines.join("\n"));
        result
    }

    /// The outline of a page just arrived at, as a snapshot gives it.
    async fn arrival(&self) -> Result<String, BrowserError> {
        self.look().await?;
        let snapshot = self.read(None).await?;
        let formatted = format_snapshot(&snapshot, MAX_ARRIVAL);
        if !formatted.truncated {
            lock(&self.driver.seen.last)
                .snapshots
                .insert(String::new(), format_lines(&snapshot));
        }
        Ok(formatted.text.trim_end().to_owned())
    }

    /// `browser_snapshot`: the outline, or what changed in it since the
    /// last one of the same part of this document.
    pub(super) async fn told_snapshot(
        &self,
        within: Option<&str>,
        full: bool,
    ) -> Result<Value, BrowserError> {
        let capture = self.driven().await;
        self.look().await?;
        let snapshot = self.read(within).await?;
        let lines = format_lines(&snapshot);
        let key = within.unwrap_or_default().trim().to_owned();
        let before = {
            let mut last = lock(&self.driver.seen.last);
            if last.snapshots.len() >= 8 && !last.snapshots.contains_key(&key) {
                last.snapshots.clear();
            }
            last.snapshots.insert(key, lines.clone())
        };
        let formatted = format_snapshot(&snapshot, MAX_SNAPSHOT_CHARS);
        let mut text = formatted.text;
        let mut truncated = formatted.truncated;
        if let Some(before) = before.filter(|_| !full) {
            let difference = compare(&before, &lines);
            if difference.len() * 2 <= lines.len().max(6) {
                // Its head: title, address, what it is scoped to.
                let head = text.split("\n\n").next().unwrap_or_default();
                truncated = false;
                text = if difference.is_empty() {
                    format!(
                        "{head}\n\nNothing changed since you were last shown this ({} lines; \
                         full: true shows them again).\n",
                        lines.len()
                    )
                } else {
                    format!(
                        "{head}\n\nChanged since you were last shown this (+ new, ~ same but \
                         with new refs, - gone; {} lines in all, full: true shows them):\n{}\n",
                        lines.len(),
                        difference.lines(MAX_SNAPSHOT_CHARS).join("\n")
                    )
                };
            }
        }
        let news = capture.driven.news();
        if !news.is_empty() {
            text.push('\n');
            text.push_str(&news.join("\n"));
            text.push('\n');
        }
        Ok(json!({
            "url": snapshot.url,
            "title": snapshot.title,
            "snapshot": text,
            "refs": formatted.refs_total,
            "truncated": truncated,
        }))
    }

    /// The browser's accessibility tree, one node a line; what fields hold
    /// is left out.
    pub(super) async fn accessibility(&self) -> Result<Value, BrowserError> {
        let tree = self
            .send(
                "Accessibility.getFullAXTree",
                json!({}),
                loft_page_script::SCRIPT_TIMEOUT,
                "reading the accessibility tree",
            )
            .await?;
        let summary = self.summary().await;
        let (text, truncated) = tree_text(&tree["nodes"], MAX_SNAPSHOT_CHARS);
        Ok(json!({
            "url": summary["url"],
            "title": summary["title"],
            "snapshot": text,
            "truncated": truncated,
        }))
    }
}

/// The nodes of an accessibility tree as indented lines, `max` characters
/// at most.
fn tree_text(nodes: &Value, max: usize) -> (String, bool) {
    let nodes: Vec<&Value> = nodes.as_array().into_iter().flatten().collect();
    let by_id: HashMap<&str, &Value> = nodes
        .iter()
        .filter_map(|n| Some((n["nodeId"].as_str()?, *n)))
        .collect();
    let mut out = String::from("Accessibility tree (what fields hold is left out):\n");
    let mut used = out.len();
    let mut stack: Vec<(&Value, usize)> = nodes
        .iter()
        .rev()
        .filter(|n| n["parentId"].is_null())
        .map(|n| (*n, 0))
        .collect();
    while let Some((node, depth)) = stack.pop() {
        let role = node["role"]["value"].as_str().unwrap_or_default();
        let name = node["name"]["value"].as_str().unwrap_or_default().trim();
        let field = matches!(role, "textbox" | "searchbox" | "spinbutton" | "combobox");
        let shown = node["ignored"] != true
            && !matches!(role, "InlineTextBox" | "none" | "")
            && !(role == "generic" && name.is_empty());
        let mut below = depth;
        if shown {
            let mut line = format!("{}{role}", "  ".repeat(depth.min(20)));
            if !name.is_empty() {
                let name: String = name.chars().take(200).collect();
                line.push_str(&format!(" {name:?}"));
            }
            for property in node["properties"].as_array().into_iter().flatten() {
                let key = property["name"].as_str().unwrap_or_default();
                let value = &property["value"]["value"];
                if matches!(
                    key,
                    "checked"
                        | "disabled"
                        | "expanded"
                        | "selected"
                        | "pressed"
                        | "invalid"
                        | "required"
                        | "level"
                        | "modal"
                        | "focused"
                ) && *value != false
                    && *value != "false"
                {
                    line.push_str(&format!(" {key}={}", value.to_string().trim_matches('"')));
                }
            }
            used += line.chars().count() + 1;
            if used > max {
                out.push_str("[Truncated]\n");
                return (out, true);
            }
            out.push_str(&line);
            out.push('\n');
            below += 1;
        }
        // The text in a field is what it holds; a node's own name repeats
        // as its text.
        if field || role == "StaticText" {
            continue;
        }
        let children: Vec<&str> = node["childIds"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        for id in children.into_iter().rev() {
            if let Some(child) = by_id.get(id) {
                let same = child["role"]["value"] == "StaticText"
                    && shown
                    && child["name"]["value"].as_str().map(str::trim) == Some(name);
                if !same {
                    stack.push((child, below));
                }
            }
        }
    }
    (out, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(text: &[&str]) -> Vec<String> {
        text.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn only_what_changed_is_told() {
        let old = lines(&[
            "# Suppliers",
            "Contoso 555 [ref=1] button \"Edit\" nth=0",
            "[ref=2] input \"Phone\" #ph",
            "[ref=3] select \"Country\" #country options=[\"Austria\", \"Belgium\"]",
            "Loading…",
        ]);
        let new = lines(&[
            "# Suppliers",
            "Adatum 111 [ref=9] button \"Edit\" nth=0",
            "Contoso 555 [ref=1] button \"Edit\" nth=1",
            "[ref=2] input \"Phone\" #ph (filled, focused)",
            "[ref=3] select \"Country\" #country value=\"Belgium\" options=[\"Austria\", \"Belgium\"]",
        ]);
        let difference = compare(&old, &new);
        assert_eq!(
            difference.lines(1000),
            lines(&[
                "+ Adatum 111 [ref=9] button \"Edit\" nth=0",
                "+ [ref=3] select \"Country\" #country value=\"Belgium\"",
                "- Loading…",
            ])
        );
        assert!(compare(&new, &new).is_empty());
        // Drawn anew: the same to read, but the old numbers are gone.
        let redrawn = compare(
            &lines(&["[ref=1] button \"A\""]),
            &lines(&["[ref=5] button \"A\""]),
        );
        assert_eq!(redrawn.lines(1000), lines(&["~ [ref=5] button \"A\""]));
    }

    #[test]
    fn password_values_are_hidden_wherever_they_show() {
        let seen = Seen::default();
        seen.keep_secret("Paper-Trail-2291");
        seen.keep_secret("abc");
        let mut value = json!({ "changes": "+ password Paper-Trail-2291.", "title": "abc" });
        seen.hide_in(&mut value);
        assert_eq!(
            value,
            json!({ "changes": "+ password [hidden].", "title": "abc" })
        );
    }
}

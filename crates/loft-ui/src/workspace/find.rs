//! Find in the conversation (⌘F, Ctrl+F): a bar over the timeline that
//! highlights what is typed in every message shown, yours and the agent's
//! replies, and steps through them (↩ next, ⇧↩ previous, Esc closes).
//!
//! Matches are found in each message's rendered text (what copying gives),
//! so Markdown markup doesn't get in the way. A message gets its document
//! (`ThreadState::ensure_markdown_for_item`) only when its source may hold
//! a match: documents are otherwise made as rows scroll into view. Work
//! folded under "Worked for …" isn't looked in, as a browser's find leaves
//! hidden text. A long thread's earlier turns are fetched while finding.

use super::WorkspaceView;
use crate::store::{Row, ThreadState};
use crate::theme::Palette;
use gpui_kit::assets::IconName;
use gpui_kit::base::{RangeHighlight, RenderedText};
use gpui_kit::component::Disableable as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Escape, Input, InputEvent, InputState};
use gpui_kit::component::text::TextViewState;
use gpui_kit::component::{Icon, Sizable as _, h_flex};
use gpui_kit::{
    AnyElement, AppContext as _, Context, Entity, InteractiveElement as _, IntoElement as _,
    ParentElement as _, Styled as _, Subscription, Window, div, px,
};
use loft_protocol::{ItemBody, ItemId, ThreadId};
use std::collections::{HashMap, HashSet};
use std::ops::Range;

/// The find bar, open on one thread.
pub(super) struct Find {
    pub(super) thread: ThreadId,
    input: Entity<InputState>,
    /// What was last looked for.
    query: String,
    hits: Vec<Hit>,
    /// Which hit is the one in turn.
    current: usize,
    /// Each document's text as it was looked through: a parse that lands
    /// (or a reply that grows) gives a different one, and is looked
    /// through again.
    searched: HashMap<ItemId, RenderedText>,
    /// Documents watched for that, and those with highlights set.
    watching: HashMap<ItemId, Subscription>,
    highlighted: HashSet<ItemId>,
    _subs: Vec<Subscription>,
}

/// One place the text occurs: a message, and the bytes of its rendered
/// text.
#[derive(Debug, Clone, PartialEq)]
struct Hit {
    item: ItemId,
    /// Its index in the thread's items.
    ix: usize,
    range: Range<usize>,
}

impl WorkspaceView {
    /// ⌘F: open the find bar on the thread in front, or focus it again.
    pub(super) fn open_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.store.read(cx).selected.clone() else {
            return;
        };
        let Some(thread) = self.store.read(cx).threads.get(&id).cloned() else {
            return;
        };
        // Text selected in the conversation (one short line) is what's
        // looked for, as in a browser.
        let selected = gpui_kit::base::TextSelection::selected_text(window, cx);
        let selected = selected.trim();
        let seed = (!selected.is_empty() && selected.len() <= 200 && !selected.contains('\n'))
            .then(|| selected.to_owned());
        if let Some(find) = &self.finding
            && find.thread == id
        {
            let input = find.input.clone();
            input.update(cx, |i, cx| {
                if let Some(seed) = seed {
                    i.set_value(seed, window, cx);
                }
                i.focus(window, cx);
            });
            self.refresh_find(true, cx);
            return;
        }
        self.close_find(cx);
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Find in conversation"));
        if let Some(seed) = seed {
            input.update(cx, |i, cx| i.set_value(seed, window, cx));
        }
        let on_input =
            cx.subscribe_in(
                &input,
                window,
                |this, _, event: &InputEvent, _, cx| match event {
                    InputEvent::Change => this.refresh_find(true, cx),
                    InputEvent::PressEnter { shift, .. } => this.step_find(!*shift, cx),
                    _ => {}
                },
            );
        // New items, rows that change, earlier turns that come.
        let on_thread = cx.observe(&thread, |this, _, cx| this.refresh_find(false, cx));
        input.update(cx, |i, cx| i.focus(window, cx));
        self.finding = Some(Find {
            thread: id,
            input,
            query: String::new(),
            hits: Vec::new(),
            current: 0,
            searched: HashMap::new(),
            watching: HashMap::new(),
            highlighted: HashSet::new(),
            _subs: vec![on_input, on_thread],
        });
        self.refresh_find(true, cx);
        cx.notify();
    }

    /// Close the find bar and take its highlights away.
    pub(super) fn close_find(&mut self, cx: &mut Context<Self>) {
        let Some(find) = self.finding.take() else {
            return;
        };
        if let Some(thread) = self.store.read(cx).threads.get(&find.thread).cloned() {
            let docs = thread.read(cx).markdown.clone();
            for id in &find.highlighted {
                if let Some(md) = docs.get(id) {
                    md.update(cx, |md, cx| md.clear_range_highlights(cx));
                }
            }
        }
        cx.notify();
    }

    /// Esc or ×: close, back to the composer.
    fn dismiss_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let thread = self.finding.as_ref().map(|f| f.thread.clone());
        self.close_find(cx);
        if let Some(thread) = thread
            && let Some(composer) = self.composers.get(&thread).cloned()
        {
            composer.update(cx, |c, cx| c.focus(window, cx));
        }
    }

    /// Look through the thread again. `typed`: the text looked for may have
    /// changed (show the hit in turn); otherwise the conversation did, and
    /// it stays where it is.
    fn refresh_find(&mut self, typed: bool, cx: &mut Context<Self>) {
        let Some(find) = &self.finding else { return };
        let Some(thread) = self.store.read(cx).threads.get(&find.thread).cloned() else {
            self.close_find(cx);
            return;
        };
        let query = find.input.read(cx).value().to_string();
        let changed = query != find.query;
        let needle: Vec<char> = query.chars().flat_map(char::to_lowercase).collect();
        let looking = !query.trim().is_empty();

        // The messages shown as rows, in order, whose source may hold it.
        let candidates: Vec<usize> = if looking {
            let t = thread.read(cx);
            t.model.as_ref().map_or(Vec::new(), |m| {
                t.rows
                    .iter()
                    .filter_map(|r| match r {
                        Row::Item(ix) => Some(*ix),
                        _ => None,
                    })
                    .filter(|&ix| match m.items.get(ix).map(|i| &i.body) {
                        Some(
                            ItemBody::AssistantMessage { text }
                            | ItemBody::UserMessage { text, .. },
                        ) => may_hold(text, &needle),
                        _ => false,
                    })
                    .collect()
            })
        } else {
            Vec::new()
        };
        let docs: Vec<(usize, ItemId, Entity<TextViewState>)> = thread.update(cx, |t, cx| {
            // Earlier turns may hold it too.
            if looking && t.has_older() {
                t.load_older(cx);
            }
            candidates
                .iter()
                .filter_map(|&ix| {
                    let md = t.ensure_markdown_for_item(ix, cx)?;
                    let id = t.model.as_ref()?.items.get(ix)?.id.clone();
                    Some((ix, id, md))
                })
                .collect()
        });

        let mut hits = Vec::new();
        let mut searched = HashMap::new();
        for (ix, id, md) in &docs {
            let text = md.read(cx).rendered_text();
            for range in find_all(text.as_str(), &needle) {
                hits.push(Hit {
                    item: id.clone(),
                    ix: *ix,
                    range,
                });
            }
            searched.insert(id.clone(), text);
        }

        // Watch each document looked in: its parse lands later, and a
        // reply being written grows.
        let mut watch = Vec::new();
        if let Some(find) = &self.finding {
            for (_, id, md) in &docs {
                if !find.watching.contains_key(id) {
                    watch.push((id.clone(), md.clone()));
                }
            }
        }
        let watched: Vec<(ItemId, Subscription)> = watch
            .into_iter()
            .map(|(id, md)| {
                let key = id.clone();
                let sub = cx.observe(&md, move |this: &mut Self, md, cx| {
                    let stale = this.finding.as_ref().is_some_and(|f| {
                        f.searched.get(&key) != Some(&md.read(cx).rendered_text())
                    });
                    if stale {
                        this.refresh_find(false, cx);
                    }
                });
                (id, sub)
            })
            .collect();

        let Some(find) = &mut self.finding else {
            return;
        };
        find.watching.extend(watched);
        // The hit in turn stays the same place while it still matches;
        // else the first from the message it was in.
        let was = find.hits.get(find.current).cloned();
        find.current = match &was {
            Some(was) => hits
                .iter()
                .position(|h| h == was)
                .unwrap_or_else(|| hits.iter().position(|h| h.ix >= was.ix).unwrap_or(0)),
            None => 0,
        };
        find.query = query;
        find.hits = hits;
        find.searched = searched;
        self.paint_hits(cx);
        if typed && changed {
            self.show_hit(cx);
        }
        cx.notify();
    }

    /// Set every document's highlights to its hits (the one in turn
    /// stronger), and take them off documents with none now.
    fn paint_hits(&mut self, cx: &mut Context<Self>) {
        let Some(find) = &mut self.finding else {
            return;
        };
        let Some(thread) = self.store.read(cx).threads.get(&find.thread).cloned() else {
            return;
        };
        let p = Palette::of(cx);
        let (all, current) = if p.dark {
            (p.warning.opacity(0.28), p.warning.opacity(0.6))
        } else {
            (p.warning.opacity(0.3), p.warning.opacity(0.75))
        };
        let mut by_doc: HashMap<ItemId, Vec<RangeHighlight>> = HashMap::new();
        for (n, hit) in find.hits.iter().enumerate() {
            let color = if n == find.current { current } else { all };
            by_doc
                .entry(hit.item.clone())
                .or_default()
                .push(RangeHighlight::new(hit.range.clone(), color));
        }
        let docs = thread.read(cx).markdown.clone();
        let gone: Vec<ItemId> = find
            .highlighted
            .iter()
            .filter(|id| !by_doc.contains_key(*id))
            .cloned()
            .collect();
        for id in &gone {
            if let Some(md) = docs.get(id) {
                md.update(cx, |md, cx| md.clear_range_highlights(cx));
            }
        }
        for (id, highlights) in &by_doc {
            if let Some(md) = docs.get(id) {
                md.update(cx, |md, cx| {
                    if let Err(err) = md.set_range_highlights(highlights.clone(), cx) {
                        tracing::debug!(?err, "find highlights");
                    }
                });
            }
        }
        find.highlighted = by_doc.into_keys().collect();
    }

    /// The next hit, or the one before.
    fn step_find(&mut self, forward: bool, cx: &mut Context<Self>) {
        let Some(find) = &mut self.finding else {
            return;
        };
        let n = find.hits.len();
        if n == 0 {
            return;
        }
        find.current = if forward {
            (find.current + 1) % n
        } else {
            (find.current + n - 1) % n
        };
        self.paint_hits(cx);
        self.show_hit(cx);
        cx.notify();
    }

    /// Scroll the hit in turn into view: its row first (it may be far off),
    /// then its line within the message. A long message of yours, folded,
    /// unfolds.
    fn show_hit(&mut self, cx: &mut Context<Self>) {
        let Some(find) = &self.finding else { return };
        let Some(hit) = find.hits.get(find.current).cloned() else {
            return;
        };
        let Some(thread) = self.store.read(cx).threads.get(&find.thread).cloned() else {
            return;
        };
        thread.update(cx, |t: &mut ThreadState, cx| {
            let Some(row) = t.rows.iter().position(|r| *r == Row::Item(hit.ix)) else {
                return;
            };
            let fold = ItemId(format!("fold:{}", hit.item.0));
            if !t.is_expanded(&fold, false) {
                t.toggle(fold, false, cx);
            }
            t.scroller.update(cx, |s, cx| {
                s.scroll_to_item(row, cx);
            });
            if let Some(md) = t.markdown.get(&hit.item).cloned() {
                md.update(cx, |md, cx| {
                    let _ = md.reveal_range(hit.range.clone(), cx);
                });
            }
        });
    }

    /// The bar, over `thread`'s timeline at the top right, while open there.
    pub(super) fn find_bar(
        &self,
        thread: &ThreadId,
        p: &Palette,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let find = self.finding.as_ref().filter(|f| &f.thread == thread)?;
        let count = if find.query.trim().is_empty() {
            String::new()
        } else if find.hits.is_empty() {
            "No results".to_owned()
        } else {
            format!("{} of {}", find.current + 1, find.hits.len())
        };
        let none = find.hits.is_empty();
        let button = |id: &'static str, icon: IconName, tip: &'static str| {
            Button::new(id)
                .ghost()
                .xsmall()
                .icon(icon)
                .cursor_pointer()
                .tooltip(tip)
        };
        let narrow = crate::theme::is_narrow(window);
        let find_w = crate::theme::popover_width(window, 340.);
        Some(
            h_flex()
                .id("find-in-thread")
                .absolute()
                .top_2()
                .right(if narrow { px(8.) } else { px(20.) })
                .w(find_w)
                .h(px(36.))
                .pl_3()
                .pr_1()
                .gap_1()
                .items_center()
                .rounded(px(10.))
                .border_1()
                .border_color(p.border)
                .bg(p.elevated)
                .shadow_md()
                .text_xs()
                .occlude()
                .on_action(cx.listener(|this, _: &Escape, window, cx| {
                    this.dismiss_find(window, cx);
                }))
                .child(
                    Icon::new(IconName::Search)
                        .xsmall()
                        .text_color(p.muted_foreground),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(Input::new(&find.input).appearance(false).small()),
                )
                .child(
                    div()
                        .flex_none()
                        .text_color(if none && !count.is_empty() {
                            p.warning
                        } else {
                            p.faint_foreground
                        })
                        .child(count),
                )
                .child(
                    button("find-prev", IconName::ChevronUp, "Previous (⇧↩)")
                        .disabled(none)
                        .on_click(cx.listener(|this, _, _, cx| this.step_find(false, cx))),
                )
                .child(
                    button("find-next", IconName::ChevronDown, "Next (↩)")
                        .disabled(none)
                        .on_click(cx.listener(|this, _, _, cx| this.step_find(true, cx))),
                )
                .child(
                    button("find-close", IconName::X, "Close (Esc)")
                        .on_click(cx.listener(|this, _, window, cx| this.dismiss_find(window, cx))),
                )
                .into_any_element(),
        )
    }
}

/// Whether a message's Markdown source may render text holding `needle`
/// (lowercased): it holds it, or does once inline markup is left out
/// (`**bold** text` renders `bold text`).
fn may_hold(source: &str, needle: &[char]) -> bool {
    if needle.is_empty() {
        return false;
    }
    let plain: String = source
        .chars()
        .filter(|c| !matches!(c, '*' | '_' | '`' | '~' | '\\'))
        .collect();
    !find_all(source, needle).is_empty() || !find_all(&plain, needle).is_empty()
}

/// Every place `needle` (lowercased chars) occurs in `hay`, ignoring case,
/// as byte ranges of `hay`, not overlapping.
fn find_all(hay: &str, needle: &[char]) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    if needle.is_empty() {
        return out;
    }
    // Each char of `hay` lowercased (one char may become several), with
    // the byte range of the char it came from.
    let mut low: Vec<(char, usize, usize)> = Vec::with_capacity(hay.len());
    for (at, c) in hay.char_indices() {
        let end = at + c.len_utf8();
        for l in c.to_lowercase() {
            low.push((l, at, end));
        }
    }
    let mut i = 0;
    while i + needle.len() <= low.len() {
        if low[i..i + needle.len()]
            .iter()
            .zip(needle)
            .all(|((l, _, _), n)| l == n)
        {
            let start = low[i].1;
            let end = low[i + needle.len() - 1].2;
            out.push(start..end);
            i += needle.len();
        } else {
            i += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lower(s: &str) -> Vec<char> {
        s.chars().flat_map(char::to_lowercase).collect()
    }

    #[test]
    fn finds_every_place_ignoring_case() {
        let hay = "Find me, FIND me, find";
        let found = find_all(hay, &lower("find"));
        assert_eq!(found, vec![0..4, 9..13, 18..22]);
        assert!(find_all(hay, &lower("")).is_empty());
        assert!(find_all(hay, &lower("nothing")).is_empty());
    }

    #[test]
    fn ranges_are_bytes_of_the_text_even_past_wide_chars() {
        let hay = "café — Café";
        let found = find_all(hay, &lower("CAFÉ"));
        assert_eq!(found.len(), 2);
        for r in found {
            assert_eq!(hay[r].to_lowercase(), "café");
        }
    }

    #[test]
    fn matches_dont_overlap() {
        assert_eq!(find_all("aaaa", &lower("aa")), vec![0..2, 2..4]);
    }

    #[test]
    fn markup_doesnt_hide_a_match_from_the_first_look() {
        assert!(may_hold("some **bold** text", &lower("bold text")));
        assert!(may_hold("Use `cargo test` now", &lower("CARGO TEST")));
        assert!(!may_hold("nothing here", &lower("bold")));
    }
}

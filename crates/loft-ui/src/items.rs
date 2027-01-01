//! Timeline rows: user bubbles, assistant prose, collapsible reasoning,
//! grouped tool activity with first-class approval prompts, turn footers.

use crate::spinner::Spinner;
use crate::store::{AppStore, Row, ThreadState, WorkStats};
use crate::theme::Palette;
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::text::TextView;
use gpui_kit::component::{Icon, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, App, Entity, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    SharedString, StatefulInteractiveElement as _, Styled as _, Window, div,
    prelude::FluentBuilder as _, px, relative,
};
use loft_client::model::ThreadModel;
use loft_protocol::{
    DecisionKind, Item, ItemBody, ItemStatus, NoticeLevel, RequestKind, RequestStatus,
    RuntimeRequest, ThreadStatus, ToolKind, TurnStatus,
};

const OUTPUT_PREVIEW_LINES: usize = 14;
/// Long messages fold to this height until "Show more".
const FOLDED_HEIGHT: f32 = 240.;

/// The file on this Mac a reply image points at: `/abs`, `~/…`,
/// `file://…`, or a path relative to the thread's folder. `None` for web
/// addresses and data URLs.
pub(crate) fn local_image_path(raw: &str, cwd: &str) -> Option<std::path::PathBuf> {
    if raw.contains("://") && !raw.starts_with("file://") || raw.starts_with("data:") {
        return None;
    }
    let path = raw.strip_prefix("file://").unwrap_or(raw);
    Some(match path.strip_prefix("~/") {
        Some(rest) => crate::host::user_home().join(rest),
        None => loft_config::path_in(cwd, path),
    })
}

/// Where Markdown images in a reply come from: files on this Mac load
/// from disk (see [`local_image_path`]); web addresses load as usual.
pub(crate) fn local_images(
    cwd: String,
    thread: Option<loft_protocol::ThreadId>,
    fit: Option<gpui_kit::Size<gpui_kit::Pixels>>,
) -> impl Fn(&gpui_kit::SharedUri) -> gpui_kit::ImageSource + Send + Sync + 'static {
    move |uri: &gpui_kit::SharedUri| match local_image_path(uri.as_ref(), &cwd) {
        // From this computer's disk, or through the daemon in a browser or
        // for another computer's thread.
        Some(path) => crate::host::image_or_blank(&path, thread.as_ref(), fit),
        None => crate::pictures::web(uri, fit),
    }
}

/// Width ÷ height of the image file at `path`, read from its header
/// (cached).
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn image_ratio(path: &std::path::Path) -> Option<f32> {
    thread_local! {
        static RATIOS: std::cell::RefCell<std::collections::HashMap<std::path::PathBuf, Option<f32>>> =
            Default::default();
    }
    RATIOS.with(|cache| {
        *cache
            .borrow_mut()
            .entry(path.to_path_buf())
            .or_insert_with(|| {
                let size = imagesize::size(path).ok()?;
                (size.width > 0 && size.height > 0).then(|| size.width as f32 / size.height as f32)
            })
    })
}

/// An image that stands as a block of its own in a reply.
struct ReplyImage {
    src: String,
    alt: String,
}

const REPLY_IMAGE_NODE: &str = "reply-image";

/// The `src` and `alt` of a lone `<img …>` tag.
fn parse_img_tag(html: &str) -> Option<ReplyImage> {
    let tag = html.trim();
    let lower = tag.to_ascii_lowercase();
    if !lower.starts_with("<img") || !tag.ends_with('>') || tag[1..].contains('<') {
        return None;
    }
    let attr = |name: &str| -> Option<String> {
        let at = lower.find(&format!(" {name}="))? + name.len() + 2;
        let rest = &tag[at..];
        let quote = rest.chars().next().filter(|c| *c == '"' || *c == '\'')?;
        let end = rest[1..].find(quote)?;
        Some(rest[1..1 + end].to_string())
    };
    let src = attr("src").filter(|s| !s.is_empty())?;
    let alt = attr("alt").unwrap_or_default().replace("&quot;", "\"");
    Some(ReplyImage { src, alt })
}

/// A block that is just one image: an HTML block holding an `<img>`, or a
/// paragraph whose only content is one.
fn reply_image_block(node: &gpui_kit::component::text::markdown_ast::Node) -> Option<ReplyImage> {
    use gpui_kit::component::text::markdown_ast::Node;
    match node {
        Node::Html(html) => parse_img_tag(&html.value),
        Node::Paragraph(para) => {
            let mut found = None;
            for child in &para.children {
                match child {
                    Node::Html(html) if found.is_none() => {
                        found = Some(parse_img_tag(&html.value)?)
                    }
                    Node::Break(_) => {}
                    Node::Text(t) if t.value.trim().is_empty() => {}
                    _ => return None,
                }
            }
            found
        }
        _ => None,
    }
}

/// A reply's Markdown view: local images load from disk, an image on its
/// own is drawn by us so it can be clicked for a large preview and
/// right-clicked to copy or save, and a file's path in backticks is a link
/// that opens the file in `thread`'s side panel.
pub(crate) fn reply_text_view(
    view: TextView,
    cwd: String,
    thread: Option<loft_protocol::ThreadId>,
) -> TextView {
    use gpui_kit::component::menu::ContextMenuExt as _;
    use gpui_kit::component::text::MarkdownNode;
    let render_cwd = cwd.clone();
    // A Markdown link to a local file ([name](/abs/path:line)) opens in the
    // side panel, like the inline-code paths the FileLinks plugin makes. The
    // default handler would hand the bare path (no scheme, a `:line` suffix)
    // to the system, which can't open it (Finder error -50).
    let link_cwd = cwd.clone();
    let link_thread = thread.clone();
    let image_thread = thread.clone();
    let source_thread = thread.clone();
    code_blocks(view)
        .plugin(crate::file_links::FileLinks {
            cwd: cwd.clone(),
            thread,
        })
        .on_link_click(move |url, _, window, cx| {
            let store = crate::windows::store_of(window, cx);
            // On another computer its files can't be looked at from here:
            // a path is taken at its word, and the panel says if it isn't
            // there.
            let elsewhere = store.as_ref().is_some_and(|s| s.read(cx).is_elsewhere());
            let target = if elsewhere {
                crate::file_links::link_path_target(url, &link_cwd)
            } else {
                crate::file_links::link_file_target(url, &link_cwd)
            };
            match (target, store, link_thread.clone()) {
                (Some(open), Some(store), Some(thread)) => {
                    store.update(cx, |s, cx| s.open_file(thread, open, cx));
                }
                // A folder is shown in Finder; a web or mail link opens in
                // the browser; anything else is never handed to the system.
                _ => match (!elsewhere)
                    .then(|| crate::file_links::link_folder_target(url, &link_cwd))
                    .flatten()
                {
                    Some(folder) => cx.reveal_path(&folder),
                    None => crate::file_links::open_outside(url, cx),
                },
            }
        })
        .image_source(local_images(cwd, source_thread, None))
        .markdown_block_parser(|node, _| {
            let image = reply_image_block(node)?;
            let markdown = format!("![{}]({})", image.alt, image.src);
            Some(
                MarkdownNode::new(REPLY_IMAGE_NODE, image)
                    .text(markdown.clone())
                    .markdown(markdown),
            )
        })
        .markdown_block_renderer(REPLY_IMAGE_NODE, move |node, window, cx| {
            let Some(image) = node.data::<ReplyImage>() else {
                return div().into_any_element();
            };
            let p = Palette::of(cx);
            let id = SharedString::from(format!(
                "reply-image-{}",
                node.source_range().map(|r| r.start).unwrap_or_default()
            ));
            // A video or a sound plays where it stands.
            if let Some(path) = local_image_path(&image.src, &render_cwd)
                && crate::video::plays(&path)
                && !crate::windows::store_of(window, cx)
                    .is_some_and(|s| s.read(cx).remote().is_some())
            {
                return crate::video::player(id, path, window, cx);
            }
            let w = (REPLY_IMAGE_WIDTH as f32)
                .min((f32::from(window.viewport_size().width) - 48.).max(160.));
            let frame = div()
                .id(id)
                .w(px(w))
                .max_w_full()
                .rounded(px(10.))
                .overflow_hidden()
                .border_1()
                .border_color(p.border)
                .cursor_pointer()
                .child({
                    use gpui_kit::StyledImage as _;
                    // An explicit size in its own proportions: the image
                    // element otherwise takes the picture's pixel height and
                    // leaves it floating in a tall box.
                    let ratio = local_image_path(&image.src, &render_cwd)
                        .and_then(|path| crate::host::image_ratio(&path, image_thread.as_ref()))
                        .unwrap_or(1.);
                    // (The width it has in a wide enough window: a narrower
                    // one doesn't make another thumbnail at every step.)
                    let widest = px(REPLY_IMAGE_WIDTH as f32);
                    let fit = gpui_kit::size(widest, widest / ratio);
                    let source = local_images(render_cwd.clone(), image_thread.clone(), Some(fit));
                    gpui_kit::img(source(&gpui_kit::SharedUri::from(image.src.clone())))
                        .w(px(w))
                        .max_w_full()
                        .h(px(w / ratio))
                        .object_fit(gpui_kit::ObjectFit::Contain)
                });
            match local_image_path(&image.src, &render_cwd) {
                Some(path) => {
                    let pic = crate::image_preview::Pic::file(path, image_thread.clone());
                    let open = pic.clone();
                    frame
                        .on_click(move |_, window, cx| {
                            crate::image_preview::open(open.clone(), window, cx)
                        })
                        .context_menu(crate::image_preview::menu(pic))
                        .into_any_element()
                }
                None => {
                    let url = image.src.clone();
                    frame
                        .on_click(move |_, _, cx| crate::file_links::open_outside(&url, cx))
                        .into_any_element()
                }
            }
        })
}

/// Tallest a code block grows before it scrolls inside itself.
const CODE_BLOCK_MAX_HEIGHT: f32 = 420.;

/// Code blocks get their language and a copy button in the top-right
/// corner. Long blocks scroll inside themselves, so the corner (and the
/// button) stays in view however long the code is.
pub(crate) fn code_blocks(view: TextView) -> TextView {
    use gpui_kit::component::text::TextViewStyle;
    let mut block = gpui_kit::StyleRefinement::default()
        .max_h(px(CODE_BLOCK_MAX_HEIGHT))
        .rounded(px(8.));
    block.overflow.y = Some(gpui_kit::Overflow::Scroll);
    view.style(TextViewStyle::default().code_block(block))
        .code_block_actions(|block, _, cx| {
            let p = Palette::of(cx);
            let code = block.code().to_string();
            // Same code, same id: its ✓ shows wherever it was copied from.
            let id = {
                use std::hash::{Hash as _, Hasher as _};
                let mut h = std::collections::hash_map::DefaultHasher::new();
                code.hash(&mut h);
                format!("code-{:x}", h.finish())
            };
            h_flex()
                .gap_1()
                .items_center()
                .pl_2()
                .children(
                    block
                        .lang()
                        .filter(|l| !l.is_empty())
                        .map(|lang| div().text_xs().text_color(p.muted_foreground).child(lang)),
                )
                .child(copy_button(id, code, "Copy code", &p))
        })
}

/// Width images in replies are shown at (the Markdown view draws images
/// without a size at text height).
const REPLY_IMAGE_WIDTH: u32 = 360;

/// Give each Markdown image in a reply a line of its own and a width, so
/// it shows as a picture rather than a text-sized glyph. Code is left alone.
pub(crate) fn sized_images(text: &str) -> std::borrow::Cow<'_, str> {
    if !text.contains("![") {
        return text.into();
    }
    let mut out = String::with_capacity(text.len() + 64);
    let mut in_fence = false;
    for line in text.split_inclusive('\n') {
        if line.trim_start().starts_with("```") || line.trim_start().starts_with("~~~") {
            in_fence = !in_fence;
            out.push_str(line);
            continue;
        }
        if in_fence || !line.contains("![") {
            out.push_str(line);
            continue;
        }
        // Outside lists and quotes an image becomes a block of its own,
        // which the reply view draws as a clickable picture. Inside them it
        // stays in the item's text, on a line of its own.
        let block = !nested_line(line);
        let mut rest = line;
        let mut in_code = false;
        while !rest.is_empty() {
            if rest.starts_with('`') {
                in_code = !in_code;
                out.push('`');
                rest = &rest[1..];
                continue;
            }
            if !in_code
                && rest.starts_with("![")
                && let Some(close) = rest.find("](")
                && let Some(end) = rest[close + 2..].find(')')
            {
                let alt = &rest[2..close];
                let url = rest[close + 2..close + 2 + end]
                    .split_whitespace()
                    .next()
                    .unwrap_or("");
                if !alt.contains(']') && !url.is_empty() {
                    let len = out.trim_end_matches([' ', '\t']).len();
                    out.truncate(len);
                    if block {
                        // A blank line before and after: an HTML block
                        // can't interrupt a paragraph, and runs on until
                        // a blank line.
                        if !out.is_empty() && !out.ends_with("\n\n") {
                            out.push_str(if out.ends_with('\n') { "\n" } else { "\n\n" });
                        }
                    } else if !out.is_empty() && !out.ends_with('\n') {
                        out.push_str("  \n");
                    }
                    let alt = alt.replace('"', "&quot;");
                    let url = url.replace('"', "%22");
                    out.push_str(&format!(
                        "<img src=\"{url}\" alt=\"{alt}\" width=\"{REPLY_IMAGE_WIDTH}\">"
                    ));
                    rest = &rest[close + 2 + end + 1..];
                    if block {
                        out.push_str("\n\n");
                        rest = rest.trim_start_matches([' ', '\t']);
                    } else if !rest.trim().is_empty() {
                        out.push_str("  \n");
                        rest = rest.trim_start_matches([' ', '\t']);
                    }
                    continue;
                }
            }
            let ch = rest.chars().next().expect("non-empty");
            out.push(ch);
            rest = &rest[ch.len_utf8()..];
        }
    }
    out.into()
}

/// A line inside a list item or a quote (indented, or starting with a
/// marker), where a blank line would break the container.
fn nested_line(line: &str) -> bool {
    if line.starts_with([' ', '\t']) {
        return true;
    }
    let t = line.trim_end();
    if t.starts_with('>') || ["- ", "* ", "+ "].iter().any(|m| t.starts_with(m)) {
        return true;
    }
    let digits = t.chars().take_while(char::is_ascii_digit).count();
    digits > 0 && (t[digits..].starts_with(". ") || t[digits..].starts_with(") "))
}

/// Long enough to fold: many lines, or a lot of text.
pub(crate) fn is_long_message(text: &str) -> bool {
    text.lines().count() > 18 || text.len() > 1500
}

/// A message the user typed, as Markdown that keeps what typing means: a
/// new line stays a new line, and `<…>` shows as typed instead of being
/// read as HTML. Code (fenced, indented, or in backticks) is left alone.
pub(crate) fn user_markdown(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + text.len() / 16 + 8);
    let mut in_fence = false;
    // A list is open: indented lines belong to its items, not to code.
    let mut in_list = false;
    // The line before was blank, or code: an indented line after it is code.
    let mut code_may_start = true;
    for line in text.split_inclusive('\n') {
        let (body, ending) = match line.strip_suffix('\n') {
            Some(body) => (body.strip_suffix('\r').unwrap_or(body), "\n"),
            None => (line, ""),
        };
        let trimmed = body.trim_start();
        let indent = body.len() - trimmed.len();
        let fence = indent < 4 && (trimmed.starts_with("```") || trimmed.starts_with("~~~"));
        if fence || in_fence {
            in_fence ^= fence;
            out.push_str(body);
            out.push_str(ending);
            code_may_start = false;
            continue;
        }
        if trimmed.is_empty() {
            out.push_str(ending);
            code_may_start = true;
            continue;
        }
        if nested_line(trimmed) && !trimmed.starts_with('>') {
            in_list = true;
        } else if indent < 2 {
            in_list = false;
        }
        if (indent >= 4 || body.starts_with('\t')) && !in_list && code_may_start {
            out.push_str(body);
            out.push_str(ending);
            continue;
        }
        code_may_start = false;
        let mut rest = body;
        let mut in_code = false;
        while let Some(ch) = rest.chars().next() {
            let after = &rest[ch.len_utf8()..];
            if ch == '`' {
                in_code = !in_code;
            } else if ch == '<'
                && !in_code
                && after.starts_with(|c: char| c.is_ascii_alphabetic() || "/!?".contains(c))
                && !["http://", "https://", "mailto:"]
                    .iter()
                    .any(|scheme| after.starts_with(scheme))
            {
                out.push('\\');
            }
            out.push(ch);
            rest = after;
        }
        // Two spaces at the end of a line: the next line starts a new one.
        if !ending.is_empty() && !body.ends_with("  ") {
            out.push_str("  ");
        }
        out.push_str(ending);
    }
    out
}

/// Text that renders as itself in the Markdown view: punctuation escaped,
/// line breaks kept.
pub(crate) fn plain_markdown(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + text.len() / 8);
    let mut prev_blank = true;
    for (i, line) in text.split('\n').enumerate() {
        let blank = line.trim().is_empty();
        if i > 0 {
            // Around a blank line: a paragraph break; else a hard break.
            out.push_str(if blank || prev_blank { "\n" } else { "  \n" });
        }
        prev_blank = blank;
        let indent = line.len() - line.trim_start().len();
        // Leading spaces would turn into a code block; keep them visible.
        for _ in 0..indent {
            out.push('\u{a0}');
        }
        for c in line.trim_start().chars() {
            if c.is_ascii_punctuation() {
                out.push('\\');
            }
            out.push(c);
        }
    }
    out
}

pub fn render_row(
    thread: &Entity<ThreadState>,
    store: &Entity<AppStore>,
    p: &Palette,
    ix: usize,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    // A view's page is made the first time its row is drawn.
    crate::view::ensure(thread, store, ix, window, cx);
    // Lazily parse Markdown only when an assistant reply enters the viewport.
    if thread.read(cx).needs_markdown_for_row(ix) {
        thread.update(cx, |s, cx| s.ensure_markdown_for_row(ix, cx));
    }
    let state = thread.read(cx);
    let (Some(model), Some(row)) = (state.model.as_ref(), state.rows.get(ix)) else {
        return div().into_any_element();
    };
    if let Row::Item(i) = row
        && crate::view::is_view(&model.items[*i])
    {
        crate::view::settle(state, &model.items[*i], cx);
    }
    // A steer right under another (a folded turn shows them together):
    // close to it, like the next bubble of one message.
    let follows_steer = matches!(row, Row::Item(i) if crate::store::is_steer(&model.items, *i))
        && ix > 0
        && matches!(state.rows.get(ix - 1), Some(Row::Item(j))
            if crate::store::is_steer(&model.items, *j));
    let narrow = crate::theme::is_narrow(window);
    let content = match row {
        // Your messages say where they're drawn (the turn map lights the
        // ticks of those in view).
        Row::Item(i) if matches!(model.items[*i].body, ItemBody::UserMessage { .. }) => {
            let drawn = state.drawn_messages.clone();
            let steer = crate::store::is_steer(&model.items, *i);
            div()
                .relative()
                .child(render_item_spaced(
                    thread,
                    state,
                    &model.items[*i],
                    p,
                    !follows_steer,
                    narrow,
                ))
                // Said while the agent was working: marked as a steer, in
                // the space a message keeps above itself. Steers said one
                // after another share the first one's mark.
                .when(steer && !follows_steer, |d| {
                    d.child(
                        h_flex()
                            .absolute()
                            .top_0()
                            .right(px(4.))
                            .gap_1()
                            .items_center()
                            .text_xs()
                            .text_color(p.faint_foreground)
                            .child(Icon::new(IconName::CornerDownRight).xsmall())
                            .child("Steer"),
                    )
                })
                .child(
                    gpui_kit::canvas(
                        move |bounds, _, _| {
                            drawn.borrow_mut().insert(ix, bounds);
                        },
                        |_, _, _, _| {},
                    )
                    .absolute()
                    .size_full(),
                )
                .into_any_element()
        }
        Row::Item(i) => render_item(thread, state, &model.items[*i], p),
        Row::ToolGroup { members } => {
            let items: Vec<&Item> = members.iter().map(|i| &model.items[*i]).collect();
            render_tool_group(thread, store, state, model, &items, p, cx)
        }
        Row::Work {
            turn_ix,
            open,
            stats,
        } => render_work_header(thread, model, *turn_ix, *open, stats, p),
        Row::WorkRollup {
            key,
            steps,
            tools,
            expanded,
        } => render_work_rollup(thread, model, key, *steps, tools, *expanded, p),
        Row::WorkStep {
            reasoning,
            tools,
            active,
            first,
            last,
        } => render_work_step(
            thread, store, state, model, *reasoning, tools, *active, *first, *last, p, cx,
        ),
        Row::Pending => render_pending(p),
        Row::Waiting => render_waiting(&model.thread.waiting_on, p),
        Row::Card(ix) => crate::info_cards::render(thread, store, state, *ix, p),
        Row::Limit => render_limit(&state.id, store, model, p),
        Row::Worktree => {
            let cfg = store.read(cx).worktrees_config.clone();
            render_worktree(&state.id, store, model, &cfg, p)
        }
        Row::Queued(id) => render_queued(&state.id, store, model, *id, p, cx),
        Row::TurnFooter { turn_ix } => {
            let agents = store.read(cx).available_harnesses();
            let changes = render_turn_changes(thread, store, state, model, *turn_ix, p);
            let footer = render_turn_footer(store, model, *turn_ix, agents, p);
            match changes {
                Some(card) => v_flex()
                    .gap(p.row_gap)
                    .child(card)
                    .child(footer)
                    .into_any_element(),
                None => footer,
            }
        }
    };
    let footer = matches!(row, Row::TurnFooter { .. });
    let step = matches!(row, Row::WorkStep { .. });
    // Under a reply, absorb the Markdown view's trailing paragraph gap.
    let after_prose = footer
        && ix > 0
        && matches!(state.rows.get(ix - 1), Some(Row::Item(i))
            if matches!(model.items[*i].body, ItemBody::AssistantMessage { .. }));
    let narrow = crate::theme::is_narrow(window);
    div()
        .w_full()
        .flex()
        .justify_center()
        .child(
            div()
                .w_full()
                .max_w(p.content_width)
                .px(if narrow { px(12.) } else { px(24.) })
                // The footer sits right under the reply it belongs to (the
                // Markdown view already ends with paragraph spacing).
                // Connected timeline steps keep their padding inside so the
                // vertical rail joins seamlessly across rows.
                .when(footer, |d| d.pt_0().pb(p.row_gap))
                .when(after_prose, |d| d.mt(px(-2.)))
                .when(!footer && !step, |d| d.py(p.row_gap / 2.))
                .when(follows_steer, |d| d.pt_0())
                .child(content),
        )
        .into_any_element()
}

pub(crate) fn render_item(
    thread: &Entity<ThreadState>,
    state: &ThreadState,
    item: &Item,
    p: &Palette,
) -> AnyElement {
    render_item_spaced(thread, state, item, p, true, false)
}

/// `render_item`; `space_above` is the room a message of yours keeps above
/// itself (none for a steer said right after another).
fn render_item_spaced(
    thread: &Entity<ThreadState>,
    state: &ThreadState,
    item: &Item,
    p: &Palette,
    space_above: bool,
    narrow: bool,
) -> AnyElement {
    if crate::ask::is_record(item) {
        return crate::ask::render_record(thread, state, item, p);
    }
    if crate::view::is_view(item) {
        return crate::view::render(state, item, p);
    }
    match &item.body {
        ItemBody::ContextSummary { text } => {
            let open = state.is_expanded(&item.id, false);
            let key = item.id.clone();
            let thread = thread.clone();
            v_flex()
                .gap_2()
                .child(
                    h_flex()
                        .id(SharedString::from(format!("context-{}", item.id)))
                        .gap_1p5()
                        .items_center()
                        .text_sm()
                        .text_color(p.muted_foreground)
                        .cursor_pointer()
                        .hover(|d| d.text_color(p.foreground))
                        .child(Icon::new(IconName::GitFork).small())
                        .child("Context loaded from the original thread")
                        .child(chevron(open))
                        .on_click(move |_, _, cx| {
                            thread.update(cx, |t, cx| t.toggle(key.clone(), false, cx));
                        }),
                )
                .when(open, |d| {
                    d.child(
                        div()
                            .pl_3()
                            .border_l_1()
                            .border_color(p.border)
                            .text_sm()
                            .text_color(p.muted_foreground)
                            .child(
                                TextView::markdown(
                                    SharedString::from(format!("context-md-{}", item.id)),
                                    text.clone(),
                                )
                                .selectable(true),
                            ),
                    )
                })
                .into_any_element()
        }
        ItemBody::Handoff {
            from_harness,
            from_model,
            to_harness,
            to_model,
            strategy,
            selected_items,
            omitted_items,
            delivery,
            text,
        } => {
            let open = state.is_expanded(&item.id, false);
            let key = item.id.clone();
            let thread = thread.clone();
            let failed = item.status == ItemStatus::Failed;
            let tone = if failed { p.danger } else { p.muted_foreground };
            let endpoint_label = |h: &loft_protocol::HarnessId, m: &Option<String>| match m {
                Some(m) if !m.trim().is_empty() => crate::workspace::pretty_model(m),
                _ => crate::workspace::harness_name(h).to_owned(),
            };
            let from_label = endpoint_label(from_harness, from_model);
            let to_label = endpoint_label(to_harness, to_model);
            let mut meta_parts = Vec::new();
            if *strategy == loft_protocol::HandoffStrategy::Delta {
                meta_parts.push("delta".to_owned());
            }
            if *selected_items > 0 || *omitted_items > 0 {
                let item_word = if *selected_items == 1 {
                    "item"
                } else {
                    "items"
                };
                let mut count = format!("{selected_items} {item_word}");
                if *omitted_items > 0 {
                    count.push_str(&format!(", {omitted_items} omitted"));
                }
                meta_parts.push(count);
            }
            if let Some(d) = delivery {
                meta_parts.push(match d {
                    loft_protocol::HandoffDelivery::Injected => "native".to_owned(),
                    loft_protocol::HandoffDelivery::Inline => "inline".to_owned(),
                });
            }
            let meta = (!meta_parts.is_empty()).then(|| meta_parts.join(" · "));
            v_flex()
                .w_full()
                .gap_2()
                .py_1()
                .child(
                    h_flex()
                        .id(SharedString::from(format!("handoff-{}", item.id)))
                        .w_full()
                        .gap_2()
                        .items_center()
                        .cursor_pointer()
                        .text_xs()
                        .text_color(tone)
                        .hover(|d| d.text_color(if failed { p.danger } else { p.foreground }))
                        .on_click(move |_, _, cx| {
                            thread.update(cx, |t, cx| t.toggle(key.clone(), false, cx));
                        })
                        .child(div().flex_1().h(px(1.)).bg(p.border))
                        .child(
                            h_flex()
                                .flex_none()
                                .gap_1p5()
                                .items_center()
                                .px_2()
                                .py(px(2.))
                                .rounded(px(999.))
                                .border_1()
                                .border_color(if failed {
                                    p.danger.opacity(0.4)
                                } else {
                                    p.border
                                })
                                .bg(p.elevated)
                                .child(Icon::new(IconName::GitCompare).xsmall())
                                .child(if failed {
                                    "Context handoff failed"
                                } else {
                                    "Context handoff"
                                })
                                .child(div().text_color(p.faint_foreground).child("·"))
                                .child(
                                    h_flex()
                                        .gap_1()
                                        .items_center()
                                        .child(crate::brand::agent_logo(
                                            from_harness.as_str(),
                                            px(12.),
                                            p,
                                        ))
                                        .child(
                                            div()
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(p.foreground)
                                                .child(from_label),
                                        ),
                                )
                                .child(
                                    Icon::new(IconName::ArrowRight)
                                        .xsmall()
                                        .text_color(p.faint_foreground),
                                )
                                .child(
                                    h_flex()
                                        .gap_1()
                                        .items_center()
                                        .child(crate::brand::agent_logo(
                                            to_harness.as_str(),
                                            px(12.),
                                            p,
                                        ))
                                        .child(
                                            div()
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(p.foreground)
                                                .child(to_label),
                                        ),
                                )
                                .child(chevron(open)),
                        )
                        .child(div().flex_1().h(px(1.)).bg(p.border)),
                )
                .when(open, |d| {
                    d.child(
                        v_flex()
                            .gap_1p5()
                            .pl_3()
                            .border_l_1()
                            .border_color(p.border)
                            .when_some(meta, |d, meta| {
                                d.child(div().text_xs().text_color(p.faint_foreground).child(meta))
                            })
                            .child(
                                div().text_sm().text_color(p.muted_foreground).child(
                                    TextView::markdown(
                                        SharedString::from(format!("handoff-md-{}", item.id)),
                                        text.clone(),
                                    )
                                    .selectable(true),
                                ),
                            ),
                    )
                })
                .into_any_element()
        }
        ItemBody::UserMessage { text, attachments } => {
            use gpui_kit::StyledImage as _;
            use gpui_kit::component::menu::ContextMenuExt as _;
            // Threads sent along as context: chips again, not the lines
            // written for the agent (Copy still gives the message as sent).
            let sent = text;
            let (text, threads) = crate::thread_ref::split(sent);
            let text: &str = &text;
            let mut images = h_flex().gap_2().justify_end().flex_wrap();
            // The message's pictures open as one gallery.
            let pics: std::rc::Rc<Vec<crate::image_preview::Pic>> = std::rc::Rc::new(
                attachments
                    .iter()
                    .filter(|a| a.is_image())
                    .map(|a| crate::image_preview::Pic::File {
                        path: a.path.clone().into(),
                        name: a.name.clone(),
                        thread: Some(item.thread_id.clone()),
                    })
                    .collect(),
            );
            let mut pic_ix = 0;
            for (ix, a) in attachments.iter().enumerate() {
                let path = std::path::PathBuf::from(&a.path);
                if !a.is_image() {
                    // A PDF or other file: opens in the side panel.
                    let (thread, open) = (item.thread_id.clone(), a.path.clone());
                    let tile = div()
                        .id(SharedString::from(format!("att-{}-{ix}", item.id)))
                        .h(px(44.))
                        .rounded(px(12.))
                        .border_1()
                        .border_color(p.border)
                        .cursor_pointer()
                        .on_click(move |_, window, cx| {
                            if let Some(store) = crate::windows::store_of(window, cx) {
                                store.update(cx, |s, cx| {
                                    s.open_file(thread.clone(), open.clone(), cx)
                                });
                            }
                        });
                    images = images.child(crate::attachments::file_tile(tile, &a.name, p).pr_3());
                    continue;
                }
                images = images.child(
                    div()
                        .id(SharedString::from(format!("att-{}-{ix}", item.id)))
                        .size(px(120.))
                        .rounded(px(12.))
                        .overflow_hidden()
                        .border_1()
                        .border_color(p.border)
                        .cursor_pointer()
                        .child(
                            gpui_kit::img(crate::host::image_or_blank(
                                &path,
                                Some(&item.thread_id),
                                Some(gpui_kit::size(px(120.), px(120.))),
                            ))
                            .size_full()
                            .object_fit(gpui_kit::ObjectFit::Cover),
                        )
                        .on_click({
                            let (pics, at) = (pics.clone(), pic_ix);
                            move |_, window, cx| {
                                crate::image_preview::open_gallery(pics.to_vec(), at, window, cx)
                            }
                        })
                        .context_menu(crate::image_preview::menu(
                            crate::image_preview::Pic::File {
                                path: path.clone(),
                                name: a.name.clone(),
                                thread: Some(item.thread_id.clone()),
                            },
                        )),
                );
                pic_ix += 1;
            }
            v_flex()
                .items_end()
                .gap_1p5()
                .when(space_above, |d| d.pt_5())
                .when(!attachments.is_empty(), |d| d.child(images))
                .when(!threads.is_empty(), |d| {
                    d.child(
                        h_flex()
                            .max_w(relative(0.82))
                            .gap_2()
                            .justify_end()
                            .flex_wrap()
                            .children(threads.iter().map(|t| crate::thread_ref::chip(t, p))),
                    )
                })
                .when(!text.is_empty(), |d| {
                    let group = SharedString::from(format!("user-{}", item.id));
                    let copy_id = format!("copy-user-{}", item.id);
                    let pinned = just_copied(&copy_id);
                    let long = is_long_message(text);
                    let fold_key = loft_protocol::ItemId(format!("fold:{}", item.id.0));
                    let open = state.is_expanded(&fold_key, false);
                    let folded = long && !open;
                    // Markdown, as in a reply: what was pasted from one
                    // (lists, code, pictures) looks the way it did there.
                    let cwd = state
                        .model
                        .as_ref()
                        .map(|m| m.thread.cwd.clone())
                        .unwrap_or_default();
                    // Its own document once find in the conversation has
                    // looked in it (to highlight what it found).
                    let view = match state.markdown.get(&item.id) {
                        Some(md) => TextView::new(md),
                        None => TextView::markdown(
                            SharedString::from(format!("user-md-{}", item.id)),
                            sized_images(&user_markdown(text)).into_owned(),
                        )
                        .selectable(true),
                    };
                    let body = reply_text_view(
                        view,
                        cwd,
                        state.model.as_ref().map(|m| m.thread.id.clone()),
                    )
                    // The bubble is the colour code has elsewhere.
                    .inline_code_style(
                        gpui_kit::StyleRefinement::default().bg(p.foreground.opacity(0.09)),
                    );
                    let toggle = long.then(|| {
                        let (thread, key) = (thread.clone(), fold_key.clone());
                        div()
                            .id(SharedString::from(format!("fold-{}", item.id)))
                            .px_1p5()
                            .py(px(2.))
                            .rounded(px(5.))
                            .text_xs()
                            .cursor_pointer()
                            .text_color(p.muted_foreground)
                            .hover(|d| d.bg(p.hover).text_color(p.foreground))
                            .child(if open { "Show less" } else { "Show more" })
                            .on_click(move |_, _, cx| {
                                let key = key.clone();
                                thread.update(cx, |t, cx| t.toggle(key, false, cx));
                            })
                    });
                    d.child(
                        v_flex()
                            .group(group.clone())
                            .w_full()
                            .items_end()
                            .gap_0p5()
                            .child(
                                div()
                                    .relative()
                                    .max_w(relative(0.82))
                                    .px_4()
                                    .py(px(9.))
                                    .rounded(px(18.))
                                    .bg(p.bubble)
                                    .text_color(p.foreground)
                                    .when(folded, |d| d.max_h(px(FOLDED_HEIGHT)).overflow_hidden())
                                    .child(body)
                                    // Fade the cut-off edge into the bubble.
                                    .when(folded, |d| {
                                        d.child(
                                            div()
                                                .absolute()
                                                .left_0()
                                                .right_0()
                                                .bottom_0()
                                                .h(px(48.))
                                                .bg(gpui_kit::linear_gradient(
                                                    180.,
                                                    gpui_kit::linear_color_stop(
                                                        p.bubble.opacity(0.),
                                                        0.,
                                                    ),
                                                    gpui_kit::linear_color_stop(p.bubble, 1.),
                                                )),
                                        )
                                    }),
                            )
                            // Under the bubble: show more, and copy on hover
                            // (always visible on narrow/touch screens or while
                            // it shows ✓).
                            .child(
                                h_flex().gap_1().items_center().children(toggle).child(
                                    div()
                                        .when(!pinned && !narrow, |d| d.invisible())
                                        .group_hover(group, |d| d.visible())
                                        .child(copy_button(
                                            copy_id,
                                            sent.clone(),
                                            "Copy message",
                                            p,
                                        )),
                                ),
                            ),
                    )
                })
                .into_any_element()
        }

        ItemBody::AssistantMessage { text } => {
            let cwd = state
                .model
                .as_ref()
                .map(|m| m.thread.cwd.clone())
                .unwrap_or_default();
            let thread_id = state.model.as_ref().map(|m| m.thread.id.clone());
            match state.markdown.get(&item.id) {
                Some(md) => reply_text_view(TextView::new(md).stream_fade(true), cwd, thread_id)
                    .into_any_element(),
                None => reply_text_view(
                    TextView::markdown(
                        SharedString::from(format!("md-{}", item.id)),
                        sized_images(text).into_owned(),
                    ),
                    cwd,
                    thread_id,
                )
                .into_any_element(),
            }
        }

        ItemBody::Reasoning { text } => {
            let thinking = item.status == ItemStatus::InProgress;
            let open = state.is_expanded(&item.id, false);
            let key = item.id.clone();
            let thread = thread.clone();
            // Agents end a thought with blank lines (and stream them ahead of
            // the next paragraph); drawn as they are, they leave a hole under
            // the text.
            let text = text.trim();
            v_flex()
                .gap_1()
                .child(
                    h_flex()
                        .id(SharedString::from(format!("reason-{}", item.id)))
                        .gap_1p5()
                        .items_center()
                        .text_sm()
                        .text_color(p.muted_foreground)
                        .cursor_pointer()
                        .hover(|d| d.text_color(p.foreground))
                        .child(Icon::new(IconName::Brain).small())
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .child(if thinking && text.is_empty() {
                                    "Thinking…".to_string()
                                } else {
                                    reasoning_summary(text).unwrap_or_else(|| "Thought".into())
                                }),
                        )
                        .when(!text.is_empty(), |d| d.child(chevron(open)))
                        .on_click(move |_, _, cx| {
                            let key = key.clone();
                            thread.update(cx, |t, cx| t.toggle(key, false, cx));
                        }),
                )
                .when(open && !text.is_empty(), |d| {
                    d.child(
                        div()
                            .ml(px(7.))
                            .pl_3()
                            .border_l_1()
                            .border_color(p.border)
                            .text_sm()
                            .text_color(p.muted_foreground)
                            .child(text.to_string()),
                    )
                })
                .into_any_element()
        }

        // Something under way (a compaction): said the way "Thinking…" is.
        ItemBody::Notice { text, .. } if item.status == ItemStatus::InProgress => {
            render_doing(IconName::FoldVertical, text.clone(), p)
        }

        ItemBody::Notice { level, text } => h_flex()
            .justify_center()
            .text_xs()
            .text_color(match level {
                NoticeLevel::Info => p.faint_foreground,
                NoticeLevel::Warning => p.warning,
            })
            .child(text.clone())
            .into_any_element(),

        ItemBody::Error { text } => h_flex()
            .gap_2()
            .items_start()
            .px_3()
            .py_2()
            .rounded(px(10.))
            .border_1()
            .border_color(p.danger.opacity(0.35))
            .bg(p.danger_soft)
            .text_sm()
            .text_color(p.foreground)
            .child(
                div()
                    .pt(px(2.))
                    .text_color(p.danger)
                    .child(Icon::new(IconName::CircleAlert).small()),
            )
            // `min_w_0`: or a long line widens the box past the window
            // instead of wrapping.
            .child(div().flex_1().min_w_0().child(text.clone()))
            .into_any_element(),

        // Tool calls are rendered as groups (`Row::ToolGroup`).
        ItemBody::ToolCall { .. } => div().into_any_element(),
    }
}

// -- turn work ---------------------------------------------------------------

/// "1m 58s", "12s", "1h 4m".
pub(crate) fn human_duration(ms: i64) -> String {
    let secs = (ms.max(0) / 1000) as u64;
    match secs {
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m {}s", secs / 60, secs % 60),
        _ => format!("{}h {}m", secs / 3600, (secs % 3600) / 60),
    }
}

fn now_ms() -> i64 {
    web_time::SystemTime::now()
        .duration_since(web_time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// A small pulsing accent dot for live work indicators.
fn pulsing_dot(size: f32, p: &Palette) -> AnyElement {
    let accent = p.accent;
    crate::spinner::looping(std::time::Duration::from_millis(1500), move |at| {
        div()
            .flex_none()
            .size(px(size))
            .rounded_full()
            .bg(accent)
            .opacity(gpui_kit::pulsating_between(0.35, 1.0)(at))
            .into_any_element()
    })
    .into_any_element()
}

/// The header over a turn's work: live while it runs, a fold once done.
/// Collapsible in both states once the turn has at least one step.
fn render_work_header(
    thread: &Entity<ThreadState>,
    model: &ThreadModel,
    turn_ix: usize,
    open: bool,
    stats: &WorkStats,
    p: &Palette,
) -> AnyElement {
    let Some(turn) = model.turns.get(turn_ix) else {
        return div().into_any_element();
    };
    let running = !turn.status.is_terminal();
    let elapsed = turn.ended_at_ms.unwrap_or_else(now_ms) - turn.started_at_ms;
    let label = if running {
        format!("Working for {}", human_duration(elapsed))
    } else {
        format!("Worked for {}", human_duration(elapsed))
    };
    let turn_id = turn.id.clone();
    let thread = thread.clone();
    let clickable = stats.steps > 0;
    // A folded turn still shows the pictures its tools saw.
    let pictures = (!open && !running)
        .then(|| {
            let work: Vec<&Item> = model
                .items
                .iter()
                .filter(|i| i.turn_id.as_ref() == Some(&turn.id) && i.parent_id.is_none())
                .collect();
            let first = work.first()?.id.clone();
            let pics: Vec<_> = work
                .iter()
                .flat_map(|i| tool_pics(i, &model.thread.cwd))
                .collect();
            (!pics.is_empty())
                .then(|| crate::image_preview::strip(format!("work-pics-{first}"), pics, p))
        })
        .flatten();
    let header = h_flex()
        .w_full()
        .pt_1()
        .gap_2()
        .items_center()
        .justify_between()
        .text_sm()
        .text_color(p.muted_foreground)
        .child(
            h_flex()
                .id(SharedString::from(format!("work-{}", turn.id.0)))
                .flex_none()
                .gap_1p5()
                .items_center()
                .when(running, |d| d.child(pulsing_dot(7., p)))
                .child(label)
                .when(clickable, |d| {
                    d.child(chevron(open))
                        .cursor_pointer()
                        .hover(|d| d.text_color(p.foreground))
                        .on_click(move |_, _, cx| {
                            thread.update(cx, |t, cx| t.toggle_work(&turn_id, cx));
                        })
                }),
        )
        .when_some(stats.label(), |d, summary| {
            d.child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_xs()
                    .text_color(p.faint_foreground)
                    .child(summary),
            )
        });
    match pictures {
        Some(pictures) => v_flex()
            .w_full()
            .gap_1()
            .child(header)
            .child(pictures)
            .into_any_element(),
        None => header.into_any_element(),
    }
}

/// Compact bar folding older completed steps in a running turn's rolling window.
fn render_work_rollup(
    thread: &Entity<ThreadState>,
    model: &ThreadModel,
    key: &loft_protocol::ItemId,
    steps: usize,
    tools: &[usize],
    expanded: bool,
    p: &Palette,
) -> AnyElement {
    let tool_items: Vec<&Item> = tools.iter().filter_map(|&i| model.items.get(i)).collect();
    let tool_summary = (!tool_items.is_empty()).then(|| summarize(&tool_items));
    let label = format!(
        "{} {} earlier {}",
        if expanded { "Hide" } else { "Show" },
        steps,
        if steps == 1 { "step" } else { "steps" }
    );
    let toggle_key = key.clone();
    let thread = thread.clone();
    let bar = h_flex()
        .id(SharedString::from(format!("rollup-{}", key.0)))
        .w_full()
        .items_center()
        .justify_between()
        .gap_2()
        .px_2p5()
        .py(px(5.))
        .rounded(px(7.))
        .border_1()
        .border_color(p.border)
        .bg(p.muted.opacity(0.45))
        .text_xs()
        .text_color(p.muted_foreground)
        .cursor_pointer()
        .hover(|d| d.bg(p.hover).text_color(p.foreground))
        .child(
            h_flex()
                .flex_none()
                .gap_1p5()
                .items_center()
                .child(chevron(expanded))
                .child(label),
        )
        .when_some(tool_summary, |d, summary| {
            d.child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_color(p.faint_foreground)
                    .child(summary),
            )
        })
        .on_click(move |_, _, cx| {
            let key = toggle_key.clone();
            thread.update(cx, |t, cx| t.toggle_rollup(key, cx));
        });
    // Folded steps still show what their tools saw.
    let pictures = (!expanded && !tool_items.is_empty())
        .then(|| tool_pictures(&tool_items, &model.thread.cwd, p))
        .flatten();
    match pictures {
        Some(pictures) => v_flex()
            .w_full()
            .gap_1()
            .child(bar)
            .child(pictures)
            .into_any_element(),
        None => bar.into_any_element(),
    }
}

/// One paired step on a turn's vertical timeline rail: an optional thought
/// coupled with the tool call(s) it immediately triggered.
#[allow(clippy::too_many_arguments)]
fn render_work_step(
    thread: &Entity<ThreadState>,
    store: &Entity<AppStore>,
    state: &ThreadState,
    model: &ThreadModel,
    reasoning: Option<usize>,
    tools: &[usize],
    active: bool,
    first: bool,
    last: bool,
    p: &Palette,
    cx: &App,
) -> AnyElement {
    let tool_items: Vec<&Item> = tools.iter().filter_map(|&i| model.items.get(i)).collect();
    let tools_running = tool_items
        .iter()
        .any(|i| i.status == ItemStatus::InProgress);
    let tools_failed = tool_items.iter().any(|i| {
        matches!(i.status, ItemStatus::Failed)
            || matches!(&i.body, ItemBody::ToolCall { is_error: true, .. })
    });
    let open_requests: Vec<&RuntimeRequest> = tool_items
        .iter()
        .filter_map(|i| model.request_for_item(&i.id))
        .filter(|r| r.status == RequestStatus::Open && !crate::ask::is_form(r))
        .collect();

    // Vertical timeline rail with dot aligned to the first line of content.
    let dot_center_y = 14.0_f32;
    let rail = div()
        .w(px(16.))
        .flex_none()
        .relative()
        .when(!first, |d| {
            d.child(
                div()
                    .absolute()
                    .left(px(5.))
                    .top_0()
                    .w(px(1.))
                    .h(px(dot_center_y))
                    .bg(p.border),
            )
        })
        .when(!last, |d| {
            d.child(
                div()
                    .absolute()
                    .left(px(5.))
                    .top(px(dot_center_y))
                    .bottom_0()
                    .w(px(1.))
                    .bg(p.border),
            )
        })
        .child(if active {
            div()
                .absolute()
                .left(px(2.))
                .top(px(dot_center_y - 3.5))
                .child(pulsing_dot(7., p))
        } else if tools_failed {
            div()
                .absolute()
                .left(px(2.5))
                .top(px(dot_center_y - 3.))
                .size(px(6.))
                .rounded_full()
                .bg(p.danger)
        } else {
            div()
                .absolute()
                .left(px(2.5))
                .top(px(dot_center_y - 3.))
                .size(px(6.))
                .rounded_full()
                .bg(p.background)
                .border_1()
                .border_color(p.muted_foreground.opacity(0.55))
        });

    let mut body = v_flex().flex_1().min_w_0().pt(px(4.)).pb(px(6.)).gap_1p5();

    if let Some(r_ix) = reasoning
        && let Some(item) = model.items.get(r_ix)
        && let ItemBody::Reasoning { text } = &item.body
    {
        let thinking = item.status == ItemStatus::InProgress;
        let open = state.is_expanded(&item.id, false);
        let key = item.id.clone();
        let thread_h = thread.clone();
        let text = text.trim();
        let (preview, truncated) = if thinking && text.is_empty() {
            ("Thinking…".to_string(), false)
        } else {
            reasoning_preview(text).unwrap_or_else(|| ("Thought".into(), false))
        };
        let shown = if open && truncated { text } else { &preview };
        body = body.child(
            h_flex()
                .id(SharedString::from(format!("reason-{}", item.id)))
                .gap_1p5()
                .items_start()
                .text_sm()
                .text_color(if active {
                    p.foreground
                } else {
                    p.muted_foreground
                })
                .when(active, |d| d.font_weight(FontWeight::MEDIUM))
                .when(truncated, |d| {
                    d.cursor_pointer()
                        .hover(|d| d.text_color(p.foreground))
                        .on_click(move |_, _, cx| {
                            let key = key.clone();
                            thread_h.update(cx, |t, cx| t.toggle(key, false, cx));
                        })
                })
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(styled_reasoning(shown, active, p)),
                )
                .when(truncated, |d| {
                    d.child(div().pt(px(3.)).flex_none().child(chevron(open)))
                }),
        );
    }

    if tool_items.len() == 1 {
        body = body.child(tool_line(thread, store, state, model, tool_items[0], p, cx));
    } else if tool_items.len() > 1 {
        let key = loft_protocol::ItemId(format!("group:{}", tool_items[0].id.0));
        let open = state.is_expanded(&key, false);
        let toggle_key = key.clone();
        let thread_h = thread.clone();
        let pill = h_flex().child(
            h_flex()
                .id(SharedString::from(format!("group-{key}")))
                .flex_none()
                .gap_1p5()
                .items_center()
                .px_2()
                .py(px(2.))
                .rounded(px(6.))
                .border_1()
                .border_color(if tools_running {
                    p.accent.opacity(0.45)
                } else if tools_failed {
                    p.danger.opacity(0.4)
                } else {
                    p.border
                })
                .bg(p.muted.opacity(0.45))
                .text_xs()
                .text_color(if tools_running {
                    p.foreground
                } else {
                    p.muted_foreground
                })
                .cursor_pointer()
                .hover(|d| d.bg(p.hover).text_color(p.foreground))
                .child(status_icon(tools_running, tools_failed, false, p))
                .child(summarize(&tool_items))
                .child(chevron(open))
                .on_click(move |_, _, cx| {
                    let key = toggle_key.clone();
                    thread_h.update(cx, |t, cx| t.toggle(key, false, cx));
                }),
        );
        body = body.child(pill);
        if open {
            let mut list = v_flex()
                .gap_1()
                .pl_2()
                .ml(px(4.))
                .border_l_1()
                .border_color(p.border);
            for item in &tool_items {
                list = list.child(tool_line(thread, store, state, model, item, p, cx));
            }
            body = body.child(list);
        }
    }

    let cwd = model.thread.cwd.as_str();
    if !tool_items.is_empty()
        && let Some(pictures) = tool_pictures(&tool_items, cwd, p)
    {
        body = body.child(pictures);
    }
    for request in open_requests {
        body = body.child(approval_card(request, store, p, cwd, &model.thread.harness));
    }

    h_flex()
        .w_full()
        .items_stretch()
        .child(rail)
        .child(body)
        .into_any_element()
}

/// The agent hasn't said anything yet (or is between steps).
fn render_pending(p: &Palette) -> AnyElement {
    render_doing(IconName::Brain, "Thinking…".into(), p)
}

/// What is going on right now, pulsing while it does.
fn render_doing(icon: IconName, what: String, p: &Palette) -> AnyElement {
    let row = h_flex()
        .gap_1p5()
        .items_center()
        .text_sm()
        .text_color(p.muted_foreground)
        .child(Icon::new(icon).small())
        .child(what);
    crate::spinner::looping(std::time::Duration::from_millis(1400), |at| {
        row.opacity(gpui_kit::pulsating_between(0.45, 1.0)(at))
            .into_any_element()
    })
    .into_any_element()
}

/// A message waiting for the current turn to end, where it will land in
/// the conversation: a dashed bubble you can send now (into the running
/// turn), reorder (drag, or the arrows), take back to edit, or drop. The
/// top one goes next.
fn render_queued(
    thread_id: &loft_protocol::ThreadId,
    store: &Entity<AppStore>,
    model: &ThreadModel,
    id: u64,
    p: &Palette,
    cx: &App,
) -> AnyElement {
    use crate::store::StoreEvent;
    use crate::workspace::DraggedQueued;
    use gpui_kit::{AppContext as _, StyledImage as _};
    let queue = &model.queue;
    let Some(ix) = queue.iter().position(|m| m.id == id) else {
        return div().into_any_element();
    };
    let q = &queue[ix];
    let count = queue.len();
    // The queue moves on by itself only after a turn that completed.
    let running = model.running_turn().is_some();
    let prev_id = ix.checked_sub(1).map(|i| queue[i].id);
    let next_id = queue.get(ix + 1).map(|m| m.id);
    let mut thumbs = h_flex().gap_1p5().flex_wrap().justify_end();
    for (n, image) in q.attachments.iter().enumerate() {
        if !image.is_image() {
            let tile = div()
                .id(SharedString::from(format!("queued-{id}-img-{n}")))
                .h(px(44.))
                .rounded(px(8.))
                .border_1()
                .border_color(p.border);
            thumbs = thumbs.child(crate::attachments::file_tile(tile, &image.name, p).pr_3());
            continue;
        }
        thumbs = thumbs.child(
            div()
                .id(SharedString::from(format!("queued-{id}-img-{n}")))
                .size(px(44.))
                .rounded(px(8.))
                .overflow_hidden()
                .border_1()
                .border_color(p.border)
                .child(
                    gpui_kit::img(crate::host::image_or_blank(
                        std::path::Path::new(&image.path),
                        Some(thread_id),
                        Some(gpui_kit::size(px(44.), px(44.))),
                    ))
                    .size_full()
                    .object_fit(gpui_kit::ObjectFit::Cover),
                ),
        );
    }
    // Threads attached as context show as chips, as in a sent message.
    let (said, threads) = crate::thread_ref::split(&q.text);
    let preview: String = said.chars().take(400).collect();
    let action = |name: &str, icon: Option<IconName>, label: Option<&'static str>| {
        h_flex()
            .id(SharedString::from(format!("{name}-{id}")))
            .gap_1()
            .items_center()
            .px_1p5()
            .py(px(3.))
            .rounded(px(6.))
            .cursor_pointer()
            .text_xs()
            .text_color(p.muted_foreground)
            .hover(|d| d.bg(p.hover).text_color(p.foreground))
            .children(icon.map(|i| Icon::new(i).xsmall()))
            .children(label)
    };
    let tip = |text: &'static str| {
        move |window: &mut Window, cx: &mut App| {
            gpui_kit::component::tooltip::Tooltip::new(text).build(window, cx)
        }
    };
    let drag = DraggedQueued {
        thread_id: thread_id.clone(),
        id,
        text: said
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or(if threads.is_empty() {
                "Image"
            } else {
                "Thread"
            })
            .to_owned(),
    };
    let drop_accent = p.accent;
    let steer_tip = match crate::keymap::hint("steer", cx) {
        _ if !running => "Send it now; the rest follow as each turn completes".to_owned(),
        k if k.is_empty() => "Send into the running turn now".to_owned(),
        k => format!("Send into the running turn now ({k} while typing)"),
    };
    // Each button acts on this message in this thread's queue.
    let on = |act: fn(
        &mut AppStore,
        loft_protocol::ThreadId,
        u64,
        u64,
        &mut gpui_kit::Context<AppStore>,
    ),
              other: u64| {
        let (store, thread_id) = (store.clone(), thread_id.clone());
        move |_: &gpui_kit::ClickEvent, _: &mut Window, cx: &mut App| {
            let thread_id = thread_id.clone();
            store.update(cx, |s, cx| act(s, thread_id, id, other, cx));
        }
    };
    let (drop_store, drop_thread) = (store.clone(), thread_id.clone());
    v_flex()
        .items_end()
        .gap_1()
        .child(
            v_flex()
                .id(SharedString::from(format!("queued-bubble-{id}")))
                .max_w(relative(0.85))
                .gap_2()
                .px_4()
                .py_2p5()
                .rounded(px(16.))
                .border_1()
                .border_dashed()
                .border_color(p.border)
                .text_sm()
                .text_color(p.muted_foreground)
                // Drag one onto another to put it there.
                .when(count > 1, |d| {
                    d.cursor_grab()
                        .on_drag(drag, |d, _, _, cx| cx.new(|_| d.clone()))
                        .drag_over::<DraggedQueued>(move |d, _, _, _| {
                            d.border_color(drop_accent).border_2()
                        })
                        .on_drop(move |d: &DraggedQueued, _, cx| {
                            if d.thread_id == drop_thread {
                                drop_store
                                    .update(cx, |s, cx| s.move_queued(&drop_thread, d.id, id, cx));
                            }
                        })
                })
                .when(!q.attachments.is_empty(), |d| d.child(thumbs))
                .when(!threads.is_empty(), |d| {
                    d.child(
                        h_flex()
                            .gap_2()
                            .justify_end()
                            .flex_wrap()
                            .children(threads.iter().map(|t| crate::thread_ref::chip(t, p))),
                    )
                })
                .when(!preview.is_empty(), |d| {
                    d.child(div().line_clamp(4).child(preview))
                }),
        )
        .child(
            h_flex()
                .gap_0p5()
                .items_center()
                .child(
                    div()
                        .px_1p5()
                        .text_xs()
                        .text_color(p.faint_foreground)
                        .child(match (running, ix) {
                            // The last turn was stopped or failed (or the
                            // daemon restarted): nothing goes by itself.
                            (false, 0) => "Queued · waiting for you",
                            (true, 0) if count > 1 => "Queued · next",
                            _ => "Queued",
                        }),
                )
                .when_some(prev_id, |d, prev_id| {
                    d.child(
                        action("queued-up", Some(IconName::ChevronUp), None)
                            .tooltip(tip("Move up"))
                            .on_click(on(
                                |s, thread, id, to, cx| s.move_queued(&thread, id, to, cx),
                                prev_id,
                            )),
                    )
                })
                .when_some(next_id, |d, next_id| {
                    d.child(
                        action("queued-down", Some(IconName::ChevronDown), None)
                            .tooltip(tip("Move down"))
                            .on_click(on(
                                |s, thread, id, to, cx| s.move_queued(&thread, id, to, cx),
                                next_id,
                            )),
                    )
                })
                .when(
                    !running || crate::model_picker::can_steer(&model.thread.harness),
                    |d| {
                        d.child(
                            action("queued-send", Some(IconName::ArrowUp), Some("Send now"))
                                .tooltip(move |window, cx| {
                                    gpui_kit::component::tooltip::Tooltip::new(steer_tip.clone())
                                        .build(window, cx)
                                })
                                .on_click(on(
                                    |s, thread, id, _, cx| s.send_queued_now(thread, id, cx),
                                    0,
                                )),
                        )
                    },
                )
                .child(
                    action("queued-edit", Some(IconName::SquarePen), None)
                        .tooltip(tip("Edit"))
                        .on_click(on(
                            |_, thread_id, id, _, cx| {
                                cx.emit(StoreEvent::EditQueued { thread_id, id })
                            },
                            0,
                        )),
                )
                .child(
                    action("queued-drop", Some(IconName::X), None)
                        .tooltip(tip("Remove"))
                        .on_click(on(|s, thread, id, _, cx| s.dequeue(&thread, id, cx), 0)),
                ),
        )
        .into_any_element()
}

/// The agent's usage limit stopped the thread: say when it resets, and
/// offer to carry on then (or show that it will, with a way out).
fn render_limit(
    thread_id: &loft_protocol::ThreadId,
    store: &Entity<AppStore>,
    model: &ThreadModel,
    p: &Palette,
) -> AnyElement {
    let Some(limit) = model.thread.limit else {
        return div().into_any_element();
    };
    let resets = limit
        .resets_at_ms
        .and_then(chrono::DateTime::from_timestamp_millis)
        .map(crate::info_cards::local_time);
    let past = limit
        .resets_at_ms
        .is_some_and(|at| at <= chrono::Utc::now().timestamp_millis());
    let what = match (&resets, limit.resume, past) {
        (Some(at), true, _) => format!("Usage limit reached. Carries on by itself at {at}."),
        (Some(at), false, true) => format!("Usage limit reached. It reset at {at}."),
        (Some(at), false, false) => format!("Usage limit reached. Resets {at}."),
        (None, ..) => "Usage limit reached.".to_owned(),
    };
    let button = |name: &'static str, label: &'static str, on: bool| {
        let (store, thread_id) = (store.clone(), thread_id.clone());
        div()
            .id(name)
            .flex_none()
            .px_2()
            .py(px(3.))
            .rounded(px(6.))
            .border_1()
            .border_color(p.border)
            .cursor_pointer()
            .text_xs()
            .text_color(p.foreground)
            .hover(|d| d.bg(p.hover))
            .child(label)
            .on_click(move |_, _, cx| {
                let thread_id = thread_id.clone();
                store.update(cx, |s, cx| s.resume_at_reset(thread_id, on, cx));
            })
    };
    h_flex()
        .gap_2()
        .items_center()
        .text_sm()
        .text_color(p.muted_foreground)
        .child(Icon::new(IconName::Hourglass).small())
        .child(div().min_w_0().child(what))
        .when(resets.is_some() && !limit.resume && !past, |d| {
            d.child(button("limit-resume", "Carry on at reset", true))
        })
        .when(limit.resume, |d| {
            d.child(button("limit-resume-off", "Cancel", false))
        })
        .into_any_element()
}

/// Its worktree's work is all in the base branch: offer to clean it up.
/// Or it was: say so, and that the next message makes a new one.
fn render_worktree(
    thread_id: &loft_protocol::ThreadId,
    store: &Entity<AppStore>,
    model: &ThreadModel,
    cfg: &loft_config::WorktreeConfig,
    p: &Palette,
) -> AnyElement {
    use loft_protocol::ThreadWorkspace;
    let button = |name: &'static str, label: &'static str, restore: bool| {
        let (store, thread_id) = (store.clone(), thread_id.clone());
        div()
            .id(name)
            .flex_none()
            .px_2()
            .py(px(3.))
            .rounded(px(6.))
            .border_1()
            .border_color(p.border)
            .cursor_pointer()
            .text_xs()
            .text_color(p.foreground)
            .hover(|d| d.bg(p.hover))
            .child(label)
            .on_click(move |_, _, cx| {
                let thread_id = thread_id.clone();
                store.update(cx, |s, cx| {
                    if restore {
                        s.restore_branch(thread_id, cx)
                    } else {
                        s.clean_up_worktree(thread_id, cx)
                    }
                });
            })
    };
    let row = h_flex()
        .gap_2()
        .items_center()
        .text_sm()
        .text_color(p.muted_foreground)
        .child(Icon::new(IconName::GitMerge).small());
    match &model.thread.workspace {
        ThreadWorkspace::Worktree { base, .. } if model.thread.landed && cfg.cleans_up() => {
            let label = if cfg.delete_branch {
                "Clean up worktree and branch"
            } else {
                "Clean up worktree"
            };
            row.child(
                div()
                    .min_w_0()
                    .child(format!("Everything in this worktree is in {base}.")),
            )
            .child(button("worktree-clean-up", label, false))
            .into_any_element()
        }
        ThreadWorkspace::Released { base, tip, .. } => row
            .child(div().min_w_0().child(format!(
                "Worktree removed: its work is in {base}. Your next message makes a new one from {base}."
            )))
            .when(tip.is_some(), |d| {
                d.child(button("worktree-restore-branch", "Restore branch", true))
            })
            .into_any_element(),
        _ => div().into_any_element(),
    }
}

/// What the thread is waiting on, in one line. A command without a
/// description is named by its text, which can be a whole script.
fn waiting_label(tasks: &[String]) -> String {
    let [task] = tasks else {
        return format!("{} background tasks", tasks.len());
    };
    let mut lines = task.lines().map(str::trim).filter(|l| !l.is_empty());
    match (lines.next(), lines.next()) {
        (Some(line), Some(_)) => format!("{line} …"),
        (Some(line), None) => line.to_owned(),
        (None, _) => "a background task".to_owned(),
    }
}

/// The turn is over, but work the agent started in the background isn't:
/// say what it's waiting on.
fn render_waiting(tasks: &[String], p: &Palette) -> AnyElement {
    let what = waiting_label(tasks);
    let row = h_flex()
        .gap_1p5()
        .items_center()
        .text_sm()
        .text_color(p.muted_foreground)
        .child(Icon::new(IconName::Hourglass).small())
        .child(div().flex_none().child("Waiting on"))
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_color(p.foreground)
                .child(what),
        );
    crate::spinner::looping(std::time::Duration::from_millis(1800), |at| {
        row.opacity(gpui_kit::pulsating_between(0.5, 1.0)(at))
            .into_any_element()
    })
    .into_any_element()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InlineStyle {
    Code,
    Bold,
}

/// Strip light inline Markdown (`**bold**`, `` `code` ``, leading `# ` headers)
/// from reasoning text and return non-overlapping highlight spans.
fn parse_inline_reasoning(text: &str) -> (String, Vec<(std::ops::Range<usize>, InlineStyle)>) {
    let mut out = String::with_capacity(text.len());
    let mut spans = Vec::new();
    for (line_ix, raw_line) in text.split('\n').enumerate() {
        if line_ix > 0 {
            out.push('\n');
        }
        let trimmed = raw_line.trim_start();
        let (line, is_heading) = {
            let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
            if (1..=6).contains(&hashes) && trimmed.as_bytes().get(hashes) == Some(&b' ') {
                (&trimmed[hashes + 1..], true)
            } else {
                (raw_line, false)
            }
        };
        let line_start = out.len();
        let mut rest = line;
        while !rest.is_empty() {
            if let Some(after_open) = rest.strip_prefix('`')
                && let Some(close) = after_open.find('`')
                && close > 0
            {
                let start = out.len();
                out.push_str(&after_open[..close]);
                spans.push((start..out.len(), InlineStyle::Code));
                rest = &after_open[close + 1..];
                continue;
            }
            if let Some(after_open) = rest.strip_prefix("**")
                && let Some(close) = after_open.find("**")
                && close > 0
            {
                let start = out.len();
                out.push_str(&after_open[..close]);
                spans.push((start..out.len(), InlineStyle::Bold));
                rest = &after_open[close + 2..];
                continue;
            }
            let ch = rest.chars().next().expect("non-empty");
            out.push(ch);
            rest = &rest[ch.len_utf8()..];
        }
        if is_heading
            && out.len() > line_start
            && spans.last().is_none_or(|(r, _)| r.end <= line_start)
        {
            spans.push((line_start..out.len(), InlineStyle::Bold));
        }
    }
    (out, spans)
}

fn styled_reasoning(text: &str, active: bool, p: &Palette) -> gpui_kit::StyledText {
    let (plain, spans) = parse_inline_reasoning(text);
    let highlights = spans.into_iter().map(|(range, kind)| {
        let style = match kind {
            InlineStyle::Code => gpui_kit::HighlightStyle {
                color: Some(if active {
                    p.foreground
                } else {
                    p.foreground.opacity(0.85)
                }),
                background_color: Some(p.foreground.opacity(0.08)),
                ..Default::default()
            },
            InlineStyle::Bold => gpui_kit::HighlightStyle {
                font_weight: Some(FontWeight::SEMIBOLD),
                color: Some(p.foreground),
                ..Default::default()
            },
        };
        (range, style)
    });
    gpui_kit::StyledText::new(plain).with_highlights(highlights)
}

/// Show short thoughts in full (no ellipsis, no chevron); fold genuinely long
/// or multi-paragraph thoughts to a clean preview (`truncated = true`).
fn reasoning_preview(text: &str) -> Option<(String, bool)> {
    const INLINE_MAX_CHARS: usize = 320;
    const INLINE_MULTI_PARA_MAX_CHARS: usize = 220;
    const INLINE_MAX_LINES: usize = 3;
    const PREVIEW_MAX_CHARS: usize = 240;

    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let non_empty_lines = text.lines().filter(|l| !l.trim().is_empty()).count();
    let total_chars = text.chars().count();
    let multi_para = text.contains("\n\n");
    let max_inline = if multi_para {
        INLINE_MULTI_PARA_MAX_CHARS
    } else {
        INLINE_MAX_CHARS
    };
    if non_empty_lines <= INLINE_MAX_LINES && total_chars <= max_inline {
        return Some((text.to_string(), false));
    }

    let first_para = text.split("\n\n").next().unwrap_or(text).trim();
    let first_lines = first_para.lines().filter(|l| !l.trim().is_empty()).count();
    if first_lines <= 2 && first_para.chars().count() <= PREVIEW_MAX_CHARS {
        return Some((first_para.to_string(), true));
    }
    let clipped = trim_reasoning_line(first_para, PREVIEW_MAX_CHARS);
    Some((clipped, true))
}

fn trim_reasoning_line(text: &str, max_chars: usize) -> String {
    const MIN_SENTENCE_CHARS: usize = 32;
    const MIN_WORD_BREAK_CHARS: usize = 30;

    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let cap_byte = text
        .char_indices()
        .nth(max_chars)
        .map(|(idx, _)| idx)
        .unwrap_or(text.len());
    let head = &text[..cap_byte];

    let mut sentence_end = None;
    let mut chars_seen = 0usize;
    let mut iter = head.char_indices().peekable();
    while let Some((idx, ch)) = iter.next() {
        chars_seen += 1;
        if chars_seen >= MIN_SENTENCE_CHARS
            && matches!(ch, '.' | '!' | '?')
            && iter.peek().is_none_or(|&(_, next)| next.is_whitespace())
        {
            sentence_end = Some(idx + ch.len_utf8());
        }
    }
    if let Some(end) = sentence_end {
        return head[..end].trim_end().to_string();
    }

    let mut cut = match head.rfind(char::is_whitespace) {
        Some(ws) if head[..ws].chars().count() >= MIN_WORD_BREAK_CHARS => ws,
        _ => cap_byte,
    };
    let mut trimmed = head[..cut].trim_end();
    if trimmed.matches('`').count() % 2 == 1
        && let Some(bt) = trimmed.rfind('`')
        && trimmed[..bt].chars().count() >= MIN_WORD_BREAK_CHARS
    {
        cut = bt;
        trimmed = head[..cut].trim_end();
    }
    if trimmed.matches("**").count() % 2 == 1
        && let Some(bold) = trimmed.rfind("**")
        && trimmed[..bold].chars().count() >= MIN_WORD_BREAK_CHARS
    {
        cut = bold;
        trimmed = head[..cut].trim_end();
    }
    let trimmed = trimmed.trim_end_matches(|c: char| {
        matches!(c, ',' | ';' | ':' | '-' | '(' | '[' | '`') || c.is_whitespace()
    });
    format!("{trimmed}…")
}

/// A thought's first line as a clean label ("Checking the parser"), used for
/// standalone collapsed reasoning rows (e.g. in the subagent panel).
fn reasoning_summary(text: &str) -> Option<String> {
    let line = text.lines().map(str::trim).find(|l| !l.is_empty())?;
    let line = line
        .strip_prefix("- ")
        .or_else(|| line.strip_prefix("• "))
        .unwrap_or(line);
    let line = line.trim_matches(|c: char| matches!(c, '*' | '#' | '_' | '>') || c.is_whitespace());
    if line.is_empty() {
        return None;
    }
    Some(trim_reasoning_line(line, 110))
}

// -- tool activity -----------------------------------------------------------

pub(crate) fn render_tool_group(
    thread: &Entity<ThreadState>,
    store: &Entity<AppStore>,
    state: &ThreadState,
    model: &ThreadModel,
    items: &[&Item],
    p: &Palette,
    cx: &App,
) -> AnyElement {
    let cwd = model.thread.cwd.as_str();
    // Questions and plans are answered in their form above the composer.
    let open_requests: Vec<&RuntimeRequest> = items
        .iter()
        .filter_map(|i| model.request_for_item(&i.id))
        .filter(|r| r.status == RequestStatus::Open && !crate::ask::is_form(r))
        .collect();
    let running = items.iter().any(|i| i.status == ItemStatus::InProgress);
    // The group's own open state: not the first tool's (they used to share
    // a key, so opening one opened the other).
    let key = loft_protocol::ItemId(format!("group:{}", items[0].id.0));

    let mut col = v_flex().gap_1();
    if items.len() > 1 && items.iter().all(|i| crate::store::is_agent(i)) {
        col = col.child(agents_group(thread, store, state, model, items, p, cx));
    } else if items.len() == 1 {
        col = col.child(tool_line(thread, store, state, model, items[0], p, cx));
    } else {
        // Closed until opened: opening while a command runs and closing
        // when it ends made the list jump with every command.
        let open = state.is_expanded(&key, false);
        let thread_h = thread.clone();
        let toggle_key = key.clone();
        col = col.child(
            h_flex()
                .id(SharedString::from(format!("group-{key}")))
                .gap_1p5()
                .items_center()
                .text_sm()
                .text_color(p.muted_foreground)
                .cursor_pointer()
                .hover(|d| d.text_color(p.foreground))
                .child(status_icon(running, false, false, p))
                .child(summarize(items))
                .child(chevron(open))
                .on_click(move |_, _, cx| {
                    let key = toggle_key.clone();
                    thread_h.update(cx, |t, cx| t.toggle(key, false, cx));
                }),
        );
        if open {
            let mut list = v_flex()
                .gap_1()
                .pl(px(7.))
                .ml(px(7.))
                .border_l_1()
                .border_color(p.border);
            for item in items {
                list = list.child(tool_line(thread, store, state, model, item, p, cx));
            }
            col = col.child(list);
        }
    }
    if let Some(pictures) = tool_pictures(items, cwd, p) {
        col = col.child(pictures);
    }
    for request in open_requests {
        col = col.child(approval_card(request, store, p, cwd, &model.thread.harness));
    }
    col.into_any_element()
}

/// The pictures a tool call saw: what it answered with (an image file it
/// read, a screenshot), else, for an agent that says only which image it
/// looked at, that file.
pub(crate) fn tool_pics(item: &Item, cwd: &str) -> Vec<crate::image_preview::Pic> {
    use crate::image_preview::Pic;
    let ItemBody::ToolCall {
        tool,
        tool_kind,
        input,
        is_error,
        images,
        ..
    } = &item.body
    else {
        return Vec::new();
    };
    let thread = Some(item.thread_id.clone());
    let read = (*tool_kind == ToolKind::FileRead)
        .then(|| {
            ["file_path", "path", "Path", "notebook_path"]
                .iter()
                .find_map(|k| input.get(*k).and_then(|v| v.as_str()))
        })
        .flatten()
        .filter(|path| !path.trim().is_empty());
    if !images.is_empty() {
        let name = read
            .and_then(|path| std::path::Path::new(path).file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| tool_label(tool));
        return images
            .iter()
            .filter(|a| a.is_image())
            .map(|a| Pic::File {
                path: a.path.clone().into(),
                name: name.clone(),
                thread: thread.clone(),
            })
            .collect();
    }
    if *is_error || item.status != ItemStatus::Completed {
        return Vec::new();
    }
    let Some(path) = read.filter(|path| {
        let lower = path.to_ascii_lowercase();
        [".png", ".jpg", ".jpeg", ".gif", ".webp"]
            .iter()
            .any(|ext| lower.ends_with(ext))
    }) else {
        return Vec::new();
    };
    vec![Pic::file(loft_config::path_in(cwd, path), thread)]
}

/// Thumbnails of what `items` saw, if they saw any pictures.
fn tool_pictures(items: &[&Item], cwd: &str, p: &Palette) -> Option<AnyElement> {
    let pics: Vec<_> = items.iter().flat_map(|i| tool_pics(i, cwd)).collect();
    (!pics.is_empty())
        .then(|| crate::image_preview::strip(format!("pics-{}", items[0].id), pics, p))
}

/// Several agents started together (subagents and/or threads): their
/// logos stacked and a count, then their cards, open while any runs.
fn agents_group(
    thread: &Entity<ThreadState>,
    store: &Entity<AppStore>,
    state: &ThreadState,
    model: &ThreadModel,
    items: &[&Item],
    p: &Palette,
    cx: &App,
) -> AnyElement {
    let live = store_live(store, model, cx);
    // (agent harness, running, failed) per card.
    let looks: Vec<(String, bool, bool)> = items
        .iter()
        .map(|item| {
            let running = crate::store::agent_running(item, &live);
            let spawned = match &item.body {
                ItemBody::ToolCall {
                    tool,
                    title,
                    output,
                    ..
                } if crate::store::is_spawn_thread(tool, title) => output
                    .as_deref()
                    .and_then(crate::store::spawned_thread_id)
                    .and_then(|id| {
                        store
                            .read(cx)
                            .workspace
                            .threads
                            .iter()
                            .find(|t| t.id == id)
                            .map(loft_protocol::Thread::without_commands)
                    }),
                _ => None,
            };
            let harness = spawned
                .as_ref()
                .map(|t| t.harness.as_str().to_owned())
                .unwrap_or_else(|| model.thread.harness.as_str().to_owned());
            let failed = match &spawned {
                Some(t) => t.status == ThreadStatus::Error,
                None => {
                    matches!(item.status, ItemStatus::Failed)
                        || matches!(&item.body, ItemBody::ToolCall { is_error: true, .. })
                }
            };
            (harness, running, failed)
        })
        .collect();
    let running = looks.iter().filter(|l| l.1).count();
    let failed = looks.iter().filter(|l| !l.1 && l.2).count();
    let done = looks.len() - running - failed;
    let all_threads = items.iter().all(|i| {
        matches!(&i.body, ItemBody::ToolCall { tool, title, .. }
            if crate::store::is_spawn_thread(tool, title))
    });
    let noun = if all_threads { "threads" } else { "agents" };
    let summary = [(running, "running"), (done, "done"), (failed, "failed")]
        .iter()
        .filter(|(n, _)| *n > 0)
        .map(|(n, w)| format!("{n} {w}"))
        .collect::<Vec<_>>()
        .join(" · ");
    let key = loft_protocol::ItemId(format!("agents:{}", items[0].id.0));
    let open = state.is_expanded(&key, running > 0);
    // Logos overlapping, like a stack of cards.
    let mut stack = h_flex().flex_none().items_center();
    for (ix, (harness, _, _)) in looks.iter().take(3).enumerate() {
        stack = stack.child(
            div()
                .size(px(26.))
                .when(ix > 0, |d| d.ml(px(-9.)))
                .rounded_full()
                .bg(p.muted)
                .border_2()
                .border_color(p.background)
                .flex()
                .items_center()
                .justify_center()
                .child(crate::brand::agent_logo(harness, px(14.), p)),
        );
    }
    let thread_h = thread.clone();
    let toggle_key = key.clone();
    let default_open = running > 0;
    let header = h_flex()
        .id(SharedString::from(format!("agents-{}", items[0].id)))
        .gap_3()
        .items_center()
        .px_2()
        .py_1p5()
        .ml(px(-8.))
        .rounded(px(10.))
        .cursor_pointer()
        .hover(|d| d.bg(p.hover))
        .child(stack)
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.foreground)
                        .child(format!("{} {noun}", items.len())),
                )
                .child(
                    h_flex()
                        .gap_1p5()
                        .items_center()
                        .text_xs()
                        .text_color(p.muted_foreground)
                        .when(running > 0, |d| {
                            d.child(div().size(px(6.)).rounded_full().bg(p.accent))
                        })
                        .child(summary),
                ),
        )
        .child(chevron(open))
        .on_click(move |_, _, cx| {
            let key = toggle_key.clone();
            thread_h.update(cx, |t, cx| t.toggle(key, default_open, cx));
        });
    let mut card = v_flex().gap_1().child(header);
    if open {
        let mut list = v_flex()
            .px_3()
            .py_1()
            .rounded(px(12.))
            .border_1()
            .border_color(p.border)
            .bg(p.muted.opacity(0.35));
        for item in items {
            list = list.child(
                div()
                    .ml(px(8.))
                    .child(tool_line(thread, store, state, model, item, p, cx)),
            );
        }
        card = card.child(list);
    }
    card.into_any_element()
}

/// The threads this one's agent started that are running now.
fn store_live(
    store: &Entity<AppStore>,
    model: &ThreadModel,
    cx: &App,
) -> std::collections::HashSet<loft_protocol::ThreadId> {
    store
        .read(cx)
        .workspace
        .threads
        .iter()
        .filter(|t| {
            t.parent.as_ref().is_some_and(|p| {
                p.thread_id == model.thread.id && p.kind == loft_protocol::ForkKind::Spawned
            }) && (matches!(
                t.status,
                ThreadStatus::Running | ThreadStatus::WaitingApproval
            ) || t.is_waiting())
        })
        .map(|t| t.id.clone())
        .collect()
}

/// One tool call. Subagents render as agent cards; file tools open the file.
pub(crate) fn tool_line(
    thread: &Entity<ThreadState>,
    store: &Entity<AppStore>,
    state: &ThreadState,
    model: &ThreadModel,
    item: &Item,
    p: &Palette,
    cx: &App,
) -> AnyElement {
    let ItemBody::ToolCall {
        tool,
        tool_kind,
        title,
        input,
        output,
        is_error,
        ..
    } = &item.body
    else {
        return div().into_any_element();
    };
    if *tool_kind == ToolKind::Subagent {
        return agent_card(store, model, item, title, p);
    }
    // An agent this one started in its own thread (orchestration).
    if crate::store::is_spawn_thread(tool, title) && !*is_error && item.status != ItemStatus::Failed
    {
        return spawned_card(store, model, item, input, output.as_deref(), p, cx);
    }
    let cwd = model.thread.cwd.as_str();
    let running = item.status == ItemStatus::InProgress;
    let failed = matches!(item.status, ItemStatus::Failed) || *is_error;
    let declined = item.status == ItemStatus::Declined;
    let output = output.as_ref().filter(|o| !o.trim().is_empty());
    // Read/Edit/Write open the file in the panel; others expand their output.
    let file = matches!(tool_kind, ToolKind::FileRead | ToolKind::FileChange)
        .then(|| {
            ["file_path", "notebook_path", "path"]
                .iter()
                .find_map(|k| input.get(*k).and_then(|v| v.as_str()))
        })
        .flatten()
        .map(|f| relative_to(f, cwd))
        .filter(|f| !f.starts_with('/'));
    // A shell command: coloured, and shown whole when opened.
    let command = (*tool_kind == ToolKind::Command)
        .then(|| {
            ["command", "cmd", "CommandLine", "command_line"]
                .iter()
                .find_map(|k| match input.get(*k) {
                    Some(serde_json::Value::String(c)) => Some(c.clone()),
                    Some(serde_json::Value::Array(parts)) => Some(
                        parts
                            .iter()
                            .filter_map(|v| v.as_str())
                            .collect::<Vec<_>>()
                            .join(" "),
                    ),
                    _ => None,
                })
                .or_else(|| {
                    let t = title.strip_prefix(&format!("{tool} ")).unwrap_or(title);
                    (!t.trim().is_empty() && t != tool).then(|| t.to_owned())
                })
        })
        .flatten()
        .filter(|c| !c.trim().is_empty());
    let open = file.is_none()
        && (output.is_some() || command.is_some())
        && state.is_expanded(&item.id, false);
    let mut detail = relative_to(
        title.strip_prefix(&format!("{tool} ")).unwrap_or(title),
        cwd,
    );
    if detail == *tool {
        if let Some(cmd) = &command {
            detail = relative_to(cmd, cwd);
        } else {
            // MCP tools have no natural title: show their arguments instead.
            detail = match input {
                serde_json::Value::Object(map) if !map.is_empty() => map
                    .iter()
                    .map(|(k, v)| match v {
                        serde_json::Value::String(s) => format!("{k}: {s}"),
                        other => format!("{k}: {other}"),
                    })
                    .collect::<Vec<_>>()
                    .join("  "),
                _ => String::new(),
            };
        }
    }
    // Orchestration tools name the threads they touch, not their ids.
    let mut label = tool_label(tool);
    let mut plain = false;
    if let Some(op) = crate::store::agentloft_mcp_op(tool, title) {
        let title_of = |id: &str| {
            store
                .read(cx)
                .workspace
                .threads
                .iter()
                .find(|t| t.id.0 == id)
                .map(|t| t.title.clone())
                .unwrap_or_else(|| id.chars().take(8).collect())
        };
        let one = input
            .get("thread_id")
            .and_then(|v| v.as_str())
            .map(title_of);
        let named = match op {
            "wait_for_threads" => Some((
                if item.status == ItemStatus::InProgress {
                    "Waiting for"
                } else {
                    "Waited for"
                },
                input
                    .get("thread_ids")
                    .and_then(|v| v.as_array())
                    .map(|ids| {
                        ids.iter()
                            .filter_map(|v| v.as_str())
                            .map(|id| format!("“{}”", title_of(id)))
                            .collect::<Vec<_>>()
                            .join(", ")
                    })
                    .unwrap_or_default(),
            )),
            "send_to_thread" => Some((
                "Messaged",
                one.map(|t| format!("“{t}”")).unwrap_or_default(),
            )),
            "stop_thread" => Some(("Stopped", one.map(|t| format!("“{t}”")).unwrap_or_default())),
            "thread_status" => Some(("Checked", one.map(|t| format!("“{t}”")).unwrap_or_default())),
            "list_agents" => Some(("Listed agents", String::new())),
            _ => None,
        };
        if let Some((verb, what)) = named {
            label = verb.to_owned();
            detail = what;
            plain = true;
        } else if tool == "Other" || tool.starts_with("Mcp_agentloft_") {
            label = format!("agentloft·{op}");
        }
    }
    let detail = single_line(&detail, 240);
    let clickable = file.is_some() || output.is_some() || command.is_some();
    let detail_text = if command.is_some() && !plain {
        let highlights = crate::shell_highlight::highlights(&detail, cx);
        gpui_kit::StyledText::new(detail)
            .with_highlights(highlights)
            .into_any_element()
    } else {
        detail.into_any_element()
    };

    let row = h_flex()
        .id(SharedString::from(format!("tool-{}", item.id)))
        .gap_1p5()
        .items_center()
        .text_sm()
        .min_w_0()
        .rounded(px(6.))
        .child(status_icon(running, failed, declined, p))
        .child(
            div()
                .flex_shrink_0()
                .font_weight(FontWeight::MEDIUM)
                .text_color(p.foreground)
                .child(label),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .when(!plain, |d| {
                    d.font_family(p.mono.clone()).text_size(p.mono_size)
                })
                .text_color(if file.is_some() {
                    p.accent
                } else {
                    p.muted_foreground
                })
                .child(detail_text),
        )
        .when(declined, |d| {
            d.child(div().text_xs().text_color(p.warning).child("denied"))
        });
    let row = if clickable {
        let thread = thread.clone();
        let store = store.clone();
        let key = item.id.clone();
        let thread_id = model.thread.id.clone();
        row.cursor_pointer()
            .hover(|d| d.bg(p.hover))
            .on_click(move |_, _, cx| match &file {
                Some(path) => {
                    let (thread_id, path) = (thread_id.clone(), path.clone());
                    store.update(cx, |s, cx| s.open_file(thread_id, path, cx));
                }
                None => {
                    let key = key.clone();
                    thread.update(cx, |t, cx| t.toggle(key, false, cx));
                }
            })
            .into_any_element()
    } else {
        row.into_any_element()
    };

    v_flex()
        .gap_1()
        .child(row)
        .when(open, |d| {
            let command = command.map(|c| {
                let highlights = crate::shell_highlight::highlights(&c, cx);
                div()
                    .text_color(p.foreground)
                    .child(gpui_kit::StyledText::new(c).with_highlights(highlights))
            });
            let output =
                output.map(|out| {
                    let (out, cut) = loft_protocol::split_cut_output(out);
                    let lines: Vec<&str> = out.lines().collect();
                    let shown = lines
                        .iter()
                        .take(OUTPUT_PREVIEW_LINES)
                        .copied()
                        .collect::<Vec<_>>()
                        .join("\n");
                    let more = lines.len().saturating_sub(OUTPUT_PREVIEW_LINES) + cut.unwrap_or(0);
                    v_flex()
                        .text_color(if failed { p.danger } else { p.muted_foreground })
                        .child(shown)
                        .when(more > 0 || cut.is_some(), |d| {
                            d.child(div().pt_1().text_color(p.faint_foreground).child(
                                if more > 0 {
                                    format!("… {more} more lines")
                                } else {
                                    // One very long line, cut.
                                    "… and more".to_owned()
                                },
                            ))
                        })
                });
            d.child(
                v_flex()
                    .ml(px(20.))
                    .px_3()
                    .py_2()
                    .gap_2()
                    .rounded(px(8.))
                    .bg(p.muted)
                    .font_family(p.mono.clone())
                    .text_size(p.mono_size)
                    .children(command)
                    .children(output),
            )
        })
        .into_any_element()
}

/// A subagent (Task/Agent tool call): description, live progress, open button.
/// An agent's mark in a circle with its status dot, which pulses while
/// it runs. The dot sits on top of the circle (drawn after it), never cut
/// by its border.
pub(crate) fn agent_avatar(
    harness: &str,
    size: f32,
    dot: gpui_kit::Hsla,
    running: bool,
    p: &Palette,
) -> AnyElement {
    let dot_size = (size * 0.34).round().max(7.);
    let ring = 2.;
    let circle = div()
        .absolute()
        .inset_0()
        .rounded_full()
        .border_1()
        .border_color(p.border)
        .bg(p.elevated)
        .flex()
        .items_center()
        .justify_center()
        .child(crate::brand::agent_logo(harness, px(size * 0.53), p));
    let badge = div()
        .absolute()
        .right(px(-ring))
        .bottom(px(-ring))
        .size(px(dot_size + ring * 2.))
        .rounded_full()
        .bg(p.background)
        .flex()
        .items_center()
        .justify_center()
        .child(div().size(px(dot_size)).rounded_full().bg(dot));
    let mut avatar = div().relative().flex_none().size(px(size)).child(circle);
    if running {
        // A soft halo that swells and fades behind the dot.
        let halo = crate::spinner::looping(std::time::Duration::from_millis(1400), move |at| {
            let t = gpui_kit::ease_in_out(at);
            let grow = dot_size * 0.9 * t;
            div()
                .absolute()
                .right(px(-ring - grow / 2.))
                .bottom(px(-ring - grow / 2.))
                .size(px(dot_size + ring * 2. + grow))
                .rounded_full()
                .bg(dot)
                .opacity(0.45 * (1. - t))
                .into_any_element()
        });
        avatar = avatar.child(halo);
    }
    avatar.child(badge).into_any_element()
}

/// How a subagent (its Agent tool call `item`) is doing.
pub(crate) struct SubagentStatus {
    pub running: bool,
    pub failed: bool,
    /// What it is doing now, else its answer.
    pub subtitle: String,
    pub elapsed: Option<String>,
}

/// Whether a subagent was launched in the background: its call returned at
/// once with a receipt, and it works on by itself.
pub(crate) fn in_background(item: &Item) -> bool {
    matches!(&item.body, ItemBody::ToolCall { output: Some(out), .. }
        if out.trim_start().starts_with("Async agent launched"))
}

/// Whether a subagent is still at work. Its call stays open until the
/// agent has finished, in the background too (the daemon closes it when the
/// agent says so). Going by whether one of its steps happens to be running
/// made it read as done between every two steps.
pub(crate) fn subagent_running(item: &Item) -> bool {
    item.status == ItemStatus::InProgress
}

pub(crate) fn subagent_status(model: &ThreadModel, item: &Item) -> SubagentStatus {
    let children: Vec<&Item> = model
        .items
        .iter()
        .filter(|i| i.parent_id.as_ref() == Some(&item.id))
        .collect();
    let background = in_background(item);
    let stopped = item.status == ItemStatus::Declined;
    let running = subagent_running(item);
    let failed = matches!(item.status, ItemStatus::Failed | ItemStatus::Declined)
        || matches!(&item.body, ItemBody::ToolCall { is_error: true, .. });
    // Under the title: what it is doing now, else what it answered.
    let latest = children.iter().rev().find_map(|i| match &i.body {
        ItemBody::ToolCall { title, .. } => Some(single_line(title, 160)),
        _ => None,
    });
    let answer = if background {
        // Its last words, once it has stopped.
        children.iter().rev().find_map(|i| match &i.body {
            ItemBody::AssistantMessage { text } => first_line(text),
            _ => None,
        })
    } else {
        match &item.body {
            ItemBody::ToolCall {
                output: Some(out), ..
            } => first_line(&crate::panel::agent::clean_report(out)),
            _ => None,
        }
    };
    let subtitle = if running {
        latest.unwrap_or_else(|| "Working…".into())
    } else if stopped {
        "Stopped".into()
    } else {
        answer.unwrap_or_else(|| {
            if failed {
                "Failed".into()
            } else {
                "Done".into()
            }
        })
    };
    let elapsed = item.started_at_ms.map(|start| {
        let end = if running {
            now_ms()
        } else if background {
            children
                .iter()
                .map(|c| c.updated_at_ms)
                .max()
                .unwrap_or(item.updated_at_ms)
        } else {
            item.updated_at_ms
        };
        human_duration(end - start)
    });
    SubagentStatus {
        running,
        failed,
        subtitle,
        elapsed,
    }
}

fn agent_card(
    store: &Entity<AppStore>,
    model: &ThreadModel,
    item: &Item,
    title: &str,
    p: &Palette,
) -> AnyElement {
    let SubagentStatus {
        running,
        failed,
        subtitle,
        elapsed,
    } = subagent_status(model, item);
    let dot = if running {
        p.accent
    } else if failed {
        p.danger
    } else {
        p.success
    };
    let store = store.clone();
    let (thread_id, item_id) = (model.thread.id.clone(), item.id.clone());
    h_flex()
        .id(SharedString::from(format!("agent-{}", item.id)))
        .gap_3()
        .items_center()
        .px_2()
        .py_1p5()
        .ml(px(-8.))
        .rounded(px(10.))
        .cursor_pointer()
        .hover(|d| d.bg(p.hover))
        .child(agent_avatar(
            model.thread.harness.as_str(),
            30.,
            dot,
            running,
            p,
        ))
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.foreground)
                        .truncate()
                        .child(single_line(title, 160)),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(p.muted_foreground)
                        .truncate()
                        .child(subtitle),
                ),
        )
        .children(elapsed.map(|e| {
            div()
                .flex_none()
                .text_xs()
                .text_color(p.faint_foreground)
                .child(e)
        }))
        .child(
            Icon::new(IconName::ChevronRight)
                .xsmall()
                .text_color(p.faint_foreground),
        )
        .on_click(move |_, _, cx| {
            let (thread_id, item_id) = (thread_id.clone(), item_id.clone());
            store.update(cx, |s, cx| s.open_agent(thread_id, item_id, cx));
        })
        .into_any_element()
}

/// A thread another agent started (`spawn_thread`): its agent, title and
/// live status; click to open it (⌘-click: beside this one).
fn spawned_card(
    store: &Entity<AppStore>,
    model: &ThreadModel,
    item: &Item,
    input: &serde_json::Value,
    output: Option<&str>,
    p: &Palette,
    cx: &App,
) -> AnyElement {
    let child = output
        .and_then(crate::store::spawned_thread_id)
        .and_then(|id| {
            store
                .read(cx)
                .workspace
                .threads
                .iter()
                .find(|t| t.id == id)
                .map(loft_protocol::Thread::without_commands)
        });
    let asked = |k: &str| {
        input
            .get(k)
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
    };
    let (harness, title, subtitle, dot, running) = match &child {
        Some(t) => {
            let (what, dot, running) = match t.status {
                _ if t.is_waiting() => ("Waiting on background work", p.accent, true),
                ThreadStatus::Running => ("Working", p.accent, true),
                ThreadStatus::WaitingApproval if t.handover.is_some() => {
                    ("Needs you in the browser", p.warning, false)
                }
                ThreadStatus::WaitingApproval => ("Needs your approval", p.warning, false),
                ThreadStatus::Error => ("Failed", p.danger, false),
                _ => ("Done", p.success, false),
            };
            let mut subtitle = crate::workspace::harness_name(&t.harness).to_owned();
            if let Some(m) = &t.model {
                subtitle.push_str(&format!(
                    " · {}",
                    store.read(cx).model_display(&t.harness, m)
                ));
            }
            if let Some(e) = &t.effort {
                subtitle.push_str(&format!(" · {e}"));
            }
            (
                t.harness.as_str().to_owned(),
                t.title.clone(),
                format!("{what} · {subtitle}"),
                dot,
                running,
            )
        }
        None => (
            asked("agent")
                .unwrap_or(model.thread.harness.as_str())
                .to_owned(),
            asked("title")
                .map(str::to_owned)
                .or_else(|| asked("prompt").and_then(first_line))
                .unwrap_or_else(|| "New agent".into()),
            "Starting agent…".into(),
            p.accent,
            item.status == ItemStatus::InProgress,
        ),
    };
    let target = child.map(|t| t.id);
    let store = store.clone();
    h_flex()
        .id(SharedString::from(format!("spawned-{}", item.id)))
        .gap_3()
        .items_center()
        .px_2()
        .py_1p5()
        .ml(px(-8.))
        .rounded(px(10.))
        .when(target.is_some(), |d| {
            d.cursor_pointer().hover(|d| d.bg(p.hover))
        })
        .child(agent_avatar(&harness, 30., dot, running, p))
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.foreground)
                        .truncate()
                        .child(single_line(&title, 160)),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(p.muted_foreground)
                        .truncate()
                        .child(subtitle),
                ),
        )
        .when(target.is_some(), |d| {
            d.child(
                h_flex()
                    .flex_none()
                    .gap_1()
                    .items_center()
                    .text_xs()
                    .text_color(p.faint_foreground)
                    .child("Open thread")
                    .child(Icon::new(IconName::ChevronRight).xsmall()),
            )
        })
        .when_some(target, |d, id| {
            d.on_click(move |e: &gpui_kit::ClickEvent, _, cx| {
                let id = id.clone();
                if e.modifiers().secondary(cx) {
                    store.update(cx, |s, cx| s.open_pane(id, cx));
                } else {
                    store.update(cx, |s, cx| s.select_thread(id, cx));
                }
            })
        })
        .into_any_element()
}

/// Collapse line breaks and excess whitespace into one line for compact rows.
/// GPUI's `.truncate()` elides each line horizontally but still honours `\n`.
pub(crate) fn single_line(text: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut count = 0;
    let mut space = false;
    for c in text.chars() {
        if c.is_whitespace() {
            if !out.is_empty() {
                space = true;
            }
            continue;
        }
        if count + usize::from(space) >= max_chars {
            out.push('…');
            break;
        }
        if space {
            out.push(' ');
            count += 1;
            space = false;
        }
        out.push(c);
        count += 1;
    }
    out
}

/// The first line of `text` with its Markdown marks dropped, if any.
pub(crate) fn first_line(text: &str) -> Option<String> {
    let line = text.lines().map(str::trim).find(|l| !l.is_empty())?;
    let plain: String = line
        .chars()
        .filter(|c| !matches!(c, '*' | '`' | '#'))
        .collect();
    let plain = plain.trim();
    (!plain.is_empty()).then(|| plain.chars().take(160).collect())
}

pub(crate) fn approval_card(
    req: &RuntimeRequest,
    store: &Entity<AppStore>,
    p: &Palette,
    cwd: &str,
    harness: &loft_protocol::HarnessId,
) -> AnyElement {
    let agent = crate::workspace::harness_name(harness);
    let input = req.detail.get("input");
    let pick = |k: &str| input.and_then(|i| i.get(k)).and_then(|v| v.as_str());
    let (headline, body) = match req.kind {
        RequestKind::FileChangeApproval => (
            format!("Allow {agent} to edit this file?"),
            pick("file_path").map(|f| relative_to(f, cwd)),
        ),
        RequestKind::Question => (format!("{agent} has a question"), None),
        RequestKind::Plan => (format!("{agent} has a plan"), None),
        RequestKind::Secret => (format!("{agent} requests a secret"), None),
        RequestKind::ToolApproval => match pick("command") {
            Some(cmd) => (
                format!("Allow {agent} to run this command?"),
                Some(cmd.to_owned()),
            ),
            None => (format!("Allow {agent} to use this tool?"), None),
        },
    };
    let summary = single_line(
        req.title
            .split_once(": ")
            .map(|(_, rest)| rest)
            .unwrap_or(&req.title),
        160,
    );
    let reason = req
        .detail
        .get("decision_reason")
        .and_then(|v| v.as_str())
        .map(str::to_owned);

    let mut buttons = h_flex().gap_2().pt_1().flex_wrap();
    for decision in &req.options {
        let decision = *decision;
        let store = store.clone();
        let (thread_id, request_id) = (req.thread_id.clone(), req.id.clone());
        // The default keys, spelled for the device in hand (⌘↩ on a Mac,
        // Ctrl+Enter elsewhere).
        let hint = match decision {
            DecisionKind::AllowOnce => crate::keymap::display("secondary-enter"),
            DecisionKind::AllowSession => crate::keymap::display("secondary-shift-enter"),
            DecisionKind::Deny => crate::keymap::display("secondary-shift-backspace"),
            DecisionKind::DenyAndStop => String::new(),
        };
        let label = if hint.is_empty() {
            decision.label().to_owned()
        } else {
            format!("{}  {hint}", decision.label())
        };
        let button = Button::new(SharedString::from(format!("{}-{decision:?}", req.id)))
            .cursor_pointer()
            .label(label)
            .small();
        let button = match decision {
            DecisionKind::AllowOnce => button.primary(),
            DecisionKind::AllowSession => button.outline(),
            DecisionKind::Deny => button.ghost(),
            DecisionKind::DenyAndStop => button.ghost().danger(),
        };
        buttons = buttons.child(button.on_click(move |_, _, cx| {
            let (thread_id, request_id) = (thread_id.clone(), request_id.clone());
            store.update(cx, |s, cx| s.respond(thread_id, request_id, decision, cx));
        }));
    }

    v_flex()
        .mt_2()
        .p_3()
        .gap_2()
        .rounded(px(12.))
        .border_1()
        .border_color(p.warning.opacity(0.35))
        .bg(p.warning_soft)
        .child(
            h_flex()
                .gap_2()
                .items_center()
                .child(
                    div()
                        .text_color(p.warning)
                        .child(Icon::new(IconName::ShieldCheck).small()),
                )
                .child(div().font_weight(FontWeight::SEMIBOLD).child(headline)),
        )
        .child(
            div()
                .text_sm()
                .text_color(p.muted_foreground)
                .child(summary),
        )
        .when_some(body, |d, body| {
            d.child(
                div()
                    .px_3()
                    .py_2()
                    .rounded(px(8.))
                    .bg(p.background)
                    .border_1()
                    .border_color(p.border)
                    .font_family(p.mono.clone())
                    .text_size(p.mono_size)
                    .child(body),
            )
        })
        .when_some(reason, |d, r| {
            d.child(div().text_xs().text_color(p.faint_foreground).child(r))
        })
        .child(buttons)
        .into_any_element()
}

/// The most files a "changed files" card lists before "N more".
const CARD_FILES: usize = 12;

/// "3 changed files +94 −80" under a finished turn, with the files it
/// touched; a file (or "Open diff") shows the turn's diff in Changes.
fn render_turn_changes(
    thread: &Entity<ThreadState>,
    store: &Entity<AppStore>,
    state: &ThreadState,
    model: &ThreadModel,
    turn_ix: usize,
    p: &Palette,
) -> Option<AnyElement> {
    let turn = model.turns.get(turn_ix)?;
    let files = turn.changes.as_ref()?;
    if files.is_empty() {
        return None;
    }
    let open = state.open_diffs.contains(&turn.id);
    let added: u32 = files.iter().map(|f| f.added).sum();
    let removed: u32 = files.iter().map(|f| f.removed).sum();
    let stat = |added: u32, removed: u32, binary: bool| {
        h_flex()
            .gap_1p5()
            .flex_shrink_0()
            .font_family(p.mono.clone())
            .text_xs()
            .when(binary, |d| {
                d.child(div().text_color(p.faint_foreground).child("binary"))
            })
            .when(!binary, |d| {
                d.child(div().text_color(p.success).child(format!("+{added}")))
                    .child(div().text_color(p.danger).child(format!("−{removed}")))
            })
    };
    let open_diff = {
        let (store, t, u) = (store.clone(), model.thread.id.clone(), turn.id.clone());
        move |path: Option<String>| {
            let (store, t, u) = (store.clone(), t.clone(), u.clone());
            move |_: &gpui_kit::ClickEvent, _: &mut Window, cx: &mut App| {
                let (t, u, path) = (t.clone(), u.clone(), path.clone());
                store.update(cx, |s, cx| s.open_turn_diff(t, u, path, cx));
            }
        }
    };
    let header = h_flex()
        .id(SharedString::from(format!("turn-changes-{}", turn.id)))
        .px_3()
        .py_2()
        .gap_2()
        .items_center()
        .cursor_pointer()
        .text_sm()
        .on_click({
            let (thread, turn_id) = (thread.clone(), turn.id.clone());
            move |_, _, cx| thread.update(cx, |t, cx| t.toggle_turn_diff(&turn_id, cx))
        })
        .child(div().text_color(p.faint_foreground).child(chevron(open)))
        .child(
            div()
                .text_color(p.foreground)
                .font_weight(FontWeight::MEDIUM)
                .child(match files.len() {
                    1 => "1 changed file".to_owned(),
                    n => format!("{n} changed files"),
                }),
        )
        .child(stat(added, removed, false))
        .child(div().flex_1())
        .child(
            Button::new(SharedString::from(format!("turn-diff-{}", turn.id)))
                .cursor_pointer()
                .icon(IconName::FileDiff)
                .label("Open diff")
                .ghost()
                .xsmall()
                .on_click(open_diff(None)),
        );
    let rows = open.then(|| {
        let mut list = v_flex().pb_1();
        for (i, f) in files.iter().take(CARD_FILES).enumerate() {
            let (dir, name) = match f.path.rsplit_once('/') {
                Some((dir, name)) => (Some(format!("{dir}/")), name),
                None => (None, f.path.as_str()),
            };
            list = list.child(
                h_flex()
                    .id(SharedString::from(format!("turn-file-{}-{i}", turn.id)))
                    .px_3()
                    .py(px(3.))
                    .gap_2()
                    .items_center()
                    .cursor_pointer()
                    .hover(|d| d.bg(p.hover))
                    .on_click(open_diff(Some(f.path.clone())))
                    .child(div().pl(px(18.)))
                    .child(crate::file_icons::icon(name, false, false, px(14.)))
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .font_family(p.mono.clone())
                            .text_size(p.mono_size)
                            .when_some(dir, |d, dir| {
                                d.child(div().text_color(p.faint_foreground).child(dir))
                            })
                            .child(div().text_color(p.foreground).child(name.to_owned())),
                    )
                    .child(stat(f.added, f.removed, f.binary)),
            );
        }
        if files.len() > CARD_FILES {
            list = list.child(
                h_flex()
                    .id(SharedString::from(format!("turn-files-more-{}", turn.id)))
                    .px_3()
                    .py(px(3.))
                    .cursor_pointer()
                    .text_xs()
                    .text_color(p.muted_foreground)
                    .hover(|d| d.bg(p.hover).text_color(p.foreground))
                    .on_click(open_diff(None))
                    .child(div().pl(px(18.)))
                    .child(format!("{} more", files.len() - CARD_FILES)),
            );
        }
        list
    });
    Some(
        v_flex()
            .w_full()
            .mt(p.row_gap / 2.)
            .rounded(px(8.))
            .border_1()
            .border_color(p.border)
            .overflow_hidden()
            .child(header)
            .children(rows)
            .into_any_element(),
    )
}

fn render_turn_footer(
    store: &Entity<AppStore>,
    model: &ThreadModel,
    turn_ix: usize,
    agents: Vec<(&'static str, &'static str)>,
    p: &Palette,
) -> AnyElement {
    use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
    let Some(turn) = model.turns.get(turn_ix) else {
        return div().into_any_element();
    };
    let (icon, label, color) = match turn.status {
        TurnStatus::Completed => (IconName::CircleCheck, "Done", p.faint_foreground),
        TurnStatus::Interrupted => (IconName::CircleStop, "Stopped", p.faint_foreground),
        TurnStatus::Failed => (IconName::CircleX, "Failed", p.danger),
        TurnStatus::Running => return div().into_any_element(),
    };
    let mut parts = Vec::new();
    if let Some(u) = &turn.usage {
        if let Some(ms) = u.duration_ms {
            parts.push(format!("{:.1}s", ms as f64 / 1000.0));
        }
        let tokens = u.input_tokens + u.cache_read_tokens + u.cache_write_tokens + u.output_tokens;
        if tokens > 0 {
            parts.push(format!("{} tokens", compact_count(tokens)));
        }
        if let Some(cost) = u.cost_usd {
            // A turn's own cost can be a fraction of a cent's tenth.
            parts.push(if cost > 0. && cost < 0.0005 {
                "<$0.001".to_owned()
            } else {
                format!("${cost:.3}")
            });
        }
    }
    let idle = model.running_turn().is_none();

    // Copy: the turn's reply (main-thread assistant text).
    let reply: Vec<&str> = model
        .items
        .iter()
        .filter(|i| i.turn_id.as_ref() == Some(&turn.id) && i.parent_id.is_none())
        .filter_map(|i| match &i.body {
            ItemBody::AssistantMessage { text } if !text.trim().is_empty() => Some(text.as_str()),
            _ => None,
        })
        .collect();
    let copy = (!reply.is_empty()).then(|| {
        copy_button(
            format!("copy-turn-{}", turn.id),
            reply.join("\n\n"),
            "Copy response",
            p,
        )
    });

    // Fork the conversation (and files) as of the end of this turn.
    let turn_harness = turn
        .harness
        .clone()
        .unwrap_or_else(|| model.thread.harness.clone());
    let multi_harness = model
        .turns
        .iter()
        .filter_map(|t| t.harness.as_ref())
        .any(|h| h != &turn_harness);
    let who = turn
        .model
        .as_deref()
        .map(crate::workspace::pretty_model)
        .or_else(|| {
            multi_harness.then(|| crate::workspace::harness_name(&turn_harness).to_owned())
        });
    let fork = idle.then(|| {
        let (store, thread_id, turn_id) = (store.clone(), model.thread.id.clone(), turn.id.clone());
        let current = turn_harness.clone();
        Button::new(SharedString::from(format!("fork-turn-{}", turn.id)))
            .cursor_pointer()
            .icon(IconName::GitFork)
            .ghost()
            .xsmall()
            .tooltip("Fork from here")
            .dropdown_menu(move |mut menu, _, _| {
                for &(id, name) in &agents {
                    let (store, t, at) = (store.clone(), thread_id.clone(), turn_id.clone());
                    let label = if id == current.as_str() {
                        format!("Fork with {name} (same conversation)")
                    } else {
                        format!("Fork with {name} (handoff summary)")
                    };
                    menu = menu.item(PopupMenuItem::new(label).on_click(move |_, _, cx| {
                        let h = loft_protocol::HarnessId(id.into());
                        let (t, at) = (t.clone(), Some(at.clone()));
                        store.update(cx, |s, cx| s.fork_thread(t, h, at, cx));
                    }));
                }
                menu
            })
    });

    // Retry: the last turn failed (signed out, offline, …); ask it again
    // without typing it again.
    let last = turn_ix + 1 == model.turns.len();
    let retry = (turn.status == TurnStatus::Failed && last && idle).then(|| {
        let (store, thread_id, turn_id) = (store.clone(), model.thread.id.clone(), turn.id.clone());
        Button::new(SharedString::from(format!("retry-{}", turn.id)))
            .cursor_pointer()
            .icon(IconName::RotateCcw)
            .label("Retry")
            .ghost()
            .xsmall()
            .tooltip("Send this turn's message again")
            .on_click(move |_, _, cx| {
                store.update(cx, |s, cx| {
                    s.retry_turn(thread_id.clone(), turn_id.clone(), cx)
                })
            })
    });

    // Undo: restore files to before this turn.
    let can_undo = turn.checkpoint_before.is_some() && idle;
    let undo = can_undo.then(|| {
        let (store, thread_id, turn_id) = (store.clone(), model.thread.id.clone(), turn.id.clone());
        let later = model.turns.len().saturating_sub(turn_ix + 1);
        Button::new(SharedString::from(format!("undo-{}", turn.id)))
            .cursor_pointer()
            .icon(IconName::RotateCw)
            .ghost()
            .xsmall()
            .tooltip("Undo this turn's changes")
            .on_click(move |_, window, cx| {
                confirm_revert(
                    store.clone(),
                    thread_id.clone(),
                    turn_id.clone(),
                    later,
                    window,
                    cx,
                )
            })
    });
    h_flex()
        .gap_1p5()
        .items_center()
        .text_xs()
        .text_color(color)
        .child(Icon::new(icon).xsmall())
        .child(
            h_flex()
                .gap_1()
                .items_center()
                .child(label)
                // The model that ran the turn; in a thread several agents
                // worked in, with that agent's logo (and its name when the
                // model isn't known).
                .when_some(who, |d, who| {
                    d.child("·")
                        .when(multi_harness, |d| {
                            d.child(crate::brand::agent_logo(turn_harness.as_str(), px(12.), p))
                        })
                        .child(who)
                })
                .children(parts.into_iter().flat_map(|part| ["·".to_owned(), part])),
        )
        .child(
            h_flex()
                .ml_1()
                .gap_px()
                .items_center()
                .text_color(p.faint_foreground)
                .children(retry)
                .children(copy)
                .children(fork)
                .children(undo),
        )
        .into_any_element()
}

/// Which copy button was clicked last, and when (for its ✓).
static COPIED: std::sync::Mutex<Option<(String, web_time::Instant)>> = std::sync::Mutex::new(None);
const COPIED_FOR: std::time::Duration = std::time::Duration::from_millis(1500);

pub(crate) fn just_copied(id: &str) -> bool {
    COPIED
        .lock()
        .ok()
        .and_then(|c| c.clone())
        .is_some_and(|(last, at)| last == id && at.elapsed() < COPIED_FOR)
}

/// A small copy-to-clipboard icon button; it shows ✓ "Copied" briefly.
fn copy_button(
    id: String,
    text: String,
    tooltip: &'static str,
    p: &Palette,
) -> gpui_kit::component::button::Button {
    let copied = just_copied(&id);
    let key = id.clone();
    Button::new(SharedString::from(id))
        .cursor_pointer()
        .icon(if copied {
            IconName::Check
        } else {
            IconName::Copy
        })
        .ghost()
        .xsmall()
        .when(copied, |b| b.text_color(p.success))
        .tooltip(if copied { "Copied" } else { tooltip })
        .on_click(move |_, window, cx| {
            cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(text.clone()));
            mark_copied(key.clone(), window, cx);
        })
}

/// Remember that copy button `id` was just used (it shows ✓ for a moment).
pub(crate) fn mark_copied(id: String, window: &mut Window, cx: &mut App) {
    if let Ok(mut c) = COPIED.lock() {
        *c = Some((id, web_time::Instant::now()));
    }
    window.refresh();
    // Back to the copy icon afterwards.
    cx.spawn(async move |cx| {
        cx.background_executor().timer(COPIED_FOR).await;
        cx.update(|cx| cx.refresh_windows());
    })
    .detach();
}

pub(crate) fn confirm_revert(
    store: Entity<AppStore>,
    thread_id: loft_protocol::ThreadId,
    turn_id: loft_protocol::TurnId,
    later_turns: usize,
    window: &mut Window,
    cx: &mut App,
) {
    use gpui_kit::component::WindowExt as _;
    use gpui_kit::component::button::{Button, ButtonVariants as _};
    use gpui_kit::component::dialog::{DialogAction, DialogClose, DialogFooter};
    let scope = match later_turns {
        0 => "the changes made in this turn".to_owned(),
        1 => "the changes made in this turn and the one after it".to_owned(),
        n => format!("the changes made in this turn and the {n} after it"),
    };
    window.open_dialog(cx, move |dialog, _, _| {
        let dialog = dialog.centered();
        let (store, thread_id, turn_id) = (store.clone(), thread_id.clone(), turn_id.clone());
        dialog
            .title("Undo changes?")
            .child(format!(
                "Files go back to how they were before this turn, discarding {scope}. The conversation is kept and the agent is told."
            ))
            .footer(
                DialogFooter::new()
                    .child(DialogClose::new().child(Button::new("cancel")
.cursor_pointer().label("Cancel")))
                    .child(DialogAction::new().child(Button::new("ok")
.cursor_pointer().danger().label("Undo changes"))),
            )
            .on_ok(move |_, _, cx| {
                let (t, u) = (thread_id.clone(), turn_id.clone());
                store.update(cx, |s, cx| s.revert_turn(t, u, cx));
                true
            })
    });
}

// -- helpers -------------------------------------------------------------------

fn status_icon(running: bool, failed: bool, declined: bool, p: &Palette) -> AnyElement {
    let slot = div()
        .size(px(14.))
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0();
    if running {
        slot.child(Spinner::new().xsmall().color(p.muted_foreground))
            .into_any_element()
    } else if failed {
        slot.text_color(p.danger)
            .child(Icon::new(IconName::CircleX).xsmall())
            .into_any_element()
    } else if declined {
        slot.text_color(p.warning)
            .child(Icon::new(IconName::Ban).xsmall())
            .into_any_element()
    } else {
        slot.text_color(p.faint_foreground)
            .child(Icon::new(IconName::Check).xsmall())
            .into_any_element()
    }
}

fn chevron(open: bool) -> AnyElement {
    Icon::new(if open {
        IconName::ChevronDown
    } else {
        IconName::ChevronRight
    })
    .xsmall()
    .into_any_element()
}

/// "Ran 2 commands, read 3 files" for a run of tool calls.
pub fn summarize(items: &[&Item]) -> String {
    let mut counts: Vec<(ToolKind, usize)> = Vec::new();
    for item in items {
        if let ItemBody::ToolCall { tool_kind, .. } = &item.body {
            match counts.iter_mut().find(|(k, _)| k == tool_kind) {
                Some((_, n)) => *n += 1,
                None => counts.push((*tool_kind, 1)),
            }
        }
    }
    let phrase = |kind: ToolKind, n: usize| -> String {
        let (verb, one, many) = match kind {
            ToolKind::Command => ("ran", "command", "commands"),
            ToolKind::FileChange => ("edited", "file", "files"),
            ToolKind::FileRead => ("read", "file", "files"),
            ToolKind::Search => ("ran", "search", "searches"),
            ToolKind::WebFetch => ("fetched", "page", "pages"),
            ToolKind::Mcp => ("called", "MCP tool", "MCP tools"),
            ToolKind::Subagent => ("ran", "agent", "agents"),
            ToolKind::Todo => ("updated", "todo list", "todo lists"),
            ToolKind::Other => ("used", "tool", "tools"),
        };
        format!("{verb} {n} {}", if n == 1 { one } else { many })
    };
    let text = counts
        .iter()
        .map(|(k, n)| phrase(*k, *n))
        .collect::<Vec<_>>()
        .join(", ");
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => text,
    }
}

/// Short display name for a tool (`mcp__server__tool` → `server·tool`).
fn tool_label(tool: &str) -> String {
    match tool.strip_prefix("mcp__") {
        Some(rest) => rest.replacen("__", "·", 1),
        None => tool.to_owned(),
    }
}

/// Show paths inside the thread's working directory relative to it.
pub fn relative_to(text: &str, cwd: &str) -> String {
    let prefix = format!("{}/", cwd.trim_end_matches('/'));
    let mut out = text.replace(&prefix, "");
    // macOS canonical paths: /private/tmp ↔ /tmp, /private/var ↔ /var.
    if let Some(short) = prefix.strip_prefix("/private") {
        out = out.replace(short, "");
    }
    out
}

fn compact_count(n: u64) -> String {
    match n {
        0..=999 => n.to_string(),
        1_000..=999_999 => format!("{:.1}k", n as f64 / 1_000.0),
        _ => format!("{:.1}M", n as f64 / 1_000_000.0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use loft_protocol::*;

    #[test]
    fn a_script_waited_on_is_one_line() {
        let label = |tasks: &[&str]| {
            waiting_label(&tasks.iter().map(|t| (*t).to_owned()).collect::<Vec<_>>())
        };
        assert_eq!(label(&["sleep 30"]), "sleep 30");
        assert_eq!(
            label(&["\ncat > a.py <<'E'\r\nx = 1\r\nE"]),
            "cat > a.py <<'E' …"
        );
        assert_eq!(label(&[" \n"]), "a background task");
        assert_eq!(label(&["a", "b"]), "2 background tasks");
    }

    #[test]
    fn reply_images_get_a_line_and_a_width() {
        let out = sized_images("Here: ![Loft](/tmp/a.png) nice");
        assert_eq!(
            out,
            "Here:\n\n<img src=\"/tmp/a.png\" alt=\"Loft\" width=\"360\">\n\nnice"
        );
        assert_eq!(
            sized_images("**1. Loft**\n![Loft](/tmp/a.png)\n\n**2.**"),
            "**1. Loft**\n\n<img src=\"/tmp/a.png\" alt=\"Loft\" width=\"360\">\n\n\n\n**2.**"
        );
        // In a list it stays in the item.
        assert_eq!(
            sized_images("- see ![x](/a.png)"),
            "- see  \n<img src=\"/a.png\" alt=\"x\" width=\"360\">"
        );
        assert_eq!(sized_images("`![x](y)`"), "`![x](y)`");
        assert_eq!(sized_images("```\n![x](y)\n```\n"), "```\n![x](y)\n```\n");
        assert_eq!(sized_images("no images"), "no images");
    }

    #[test]
    fn lone_img_tags_parse() {
        let img = parse_img_tag("<img src=\"/tmp/a.png\" alt=\"A &quot;b&quot;\" width=\"360\">")
            .unwrap();
        assert_eq!(
            (img.src.as_str(), img.alt.as_str()),
            ("/tmp/a.png", "A \"b\"")
        );
        assert!(parse_img_tag("<img alt=\"x\">").is_none());
        assert!(parse_img_tag("<img src=\"a\"> <b>").is_none());
        assert!(parse_img_tag("<p>hi</p>").is_none());
        assert_eq!(local_image_path("https://x.dev/a.png", "/w"), None);
        // A Windows computer's file, as a URL and as Antigravity gives it.
        for raw in ["file:///C:/me/a.png", "/C:/me/a.png", "C:/me/a.png"] {
            assert_eq!(
                local_image_path(raw, r"C:\proj"),
                Some(std::path::PathBuf::from("C:/me/a.png"))
            );
        }
        assert_eq!(
            local_image_path("a.png", "/w"),
            Some(std::path::PathBuf::from("/w/a.png"))
        );
    }

    fn tool(kind: ToolKind) -> Item {
        Item {
            id: ItemId::new(),
            thread_id: ThreadId::new(),
            turn_id: None,
            ordinal: 0,
            status: ItemStatus::Completed,
            body: ItemBody::ToolCall {
                tool: "x".into(),
                tool_kind: kind,
                title: "t".into(),
                input: serde_json::Value::Null,
                output: None,
                is_error: false,
                images: Vec::new(),
            },
            updated_at_ms: 0,
            parent_id: None,
            started_at_ms: None,
        }
    }

    #[test]
    fn typed_messages_keep_their_lines_and_angle_brackets() {
        // A new line stays one; Markdown stays Markdown.
        assert_eq!(user_markdown("a\n**b**\n\nc"), "a  \n**b**  \n\nc");
        assert_eq!(user_markdown("- one\n- two\n"), "- one  \n- two  \n");
        // What would be read as HTML shows as typed; links and code don't change.
        assert_eq!(
            user_markdown("a <div> `<b>` Vec<String> 1 < 2 <https://x.dev>"),
            "a \\<div> `<b>` Vec\\<String> 1 < 2 <https://x.dev>"
        );
        assert_eq!(
            user_markdown("```html\n<p>\n```\n<p>"),
            "```html\n<p>\n```\n\\<p>"
        );
        // Indented code after a blank line is code; under a list item it is text.
        assert_eq!(user_markdown("x\n\n    <p>\n"), "x  \n\n    <p>\n");
        assert_eq!(user_markdown("- a\n\n    <p>\n"), "- a  \n\n    \\<p>  \n");
    }

    #[test]
    fn plain_text_survives_markdown() {
        assert_eq!(plain_markdown("a*b*"), "a\\*b\\*");
        assert_eq!(plain_markdown("# hi\nnext"), "\\# hi  \nnext");
        assert_eq!(plain_markdown("p1\n\np2"), "p1\n\np2");
        assert!(plain_markdown("    code").starts_with('\u{a0}'));
        assert!(is_long_message(&"line\n".repeat(20)));
        assert!(!is_long_message("short"));
    }

    #[test]
    fn summaries_read_naturally() {
        let items = [
            tool(ToolKind::Command),
            tool(ToolKind::FileRead),
            tool(ToolKind::Command),
        ];
        let refs: Vec<&Item> = items.iter().collect();
        assert_eq!(summarize(&refs), "Ran 2 commands, read 1 file");
        assert_eq!(summarize(&[&tool(ToolKind::FileChange)]), "Edited 1 file");
    }

    #[test]
    fn paths_become_relative() {
        assert_eq!(
            relative_to("/private/tmp/repo/src/a.rs", "/private/tmp/repo"),
            "src/a.rs"
        );
        assert_eq!(relative_to("cat /tmp/repo/x", "/private/tmp/repo"), "cat x");
        assert_eq!(compact_count(12_345), "12.3k");
    }

    #[test]
    fn single_line_collapses_heredocs_and_caps_length() {
        let cmd = ".venv/bin/python - <<'PY'\nfrom PIL import Image\n\n    for y in range(h):\n        print(y)\nPY\n";
        assert_eq!(
            single_line(cmd, 240),
            ".venv/bin/python - <<'PY' from PIL import Image for y in range(h): print(y) PY"
        );
        assert_eq!(single_line("  \r\n\t ", 40), "");
        assert_eq!(single_line("hello   ", 5), "hello");
        assert_eq!(single_line("hello!", 5), "hello…");
        assert_eq!(single_line("hello world", 6), "hello…");
        assert_eq!(single_line("hello world", 7), "hello w…");
    }

    #[test]
    fn reasoning_summary_avoids_mid_word_and_backtick_cuts() {
        assert_eq!(
            reasoning_summary("**Checking the parser**\nMore details"),
            Some("Checking the parser".into())
        );
        // Prefers a complete first sentence inside the cap.
        let s = "Initial assumption targets command registration limits in the selector. Next I will inspect the fixtures and compare payloads across harnesses.";
        assert_eq!(
            reasoning_summary(s),
            Some("Initial assumption targets command registration limits in the selector.".into())
        );
        // Without an early sentence end, breaks on a word boundary and drops unclosed backticks.
        let bt = "Session update fixture payload reveals available commands schema across all harnesses, specifically exposing `input_schema_definition` and metadata";
        let out = reasoning_summary(bt).unwrap();
        assert!(out.ends_with('…'));
        assert_eq!(out.matches('`').count() % 2, 0);
        assert!(!out.contains("exposing `i"));
    }

    #[test]
    fn reasoning_preview_shows_short_thoughts_in_full_and_folds_long_ones() {
        let short = "Session update fixture payload reveals available commands schema, specifically exposing `init`, `review`, and `compact`.";
        assert_eq!(reasoning_preview(short), Some((short.into(), false)));

        let long = format!(
            "First paragraph explains the overall approach.\n\n{}",
            "More detailed chain of thought. ".repeat(15)
        );
        let (preview, truncated) = reasoning_preview(&long).unwrap();
        assert!(truncated);
        assert_eq!(preview, "First paragraph explains the overall approach.");
    }

    #[test]
    fn inline_reasoning_formats_code_and_bold() {
        let (plain, spans) = parse_inline_reasoning("**Commands**: exposing `init` and `review`.");
        assert_eq!(plain, "Commands: exposing init and review.");
        assert_eq!(spans.len(), 3);
        assert_eq!(
            (&plain[spans[0].0.clone()], spans[0].1),
            ("Commands", InlineStyle::Bold)
        );
        assert_eq!(
            (&plain[spans[1].0.clone()], spans[1].1),
            ("init", InlineStyle::Code)
        );
        assert_eq!(
            (&plain[spans[2].0.clone()], spans[2].1),
            ("review", InlineStyle::Code)
        );
    }

    #[test]
    fn agentloft_mcp_op_matches_canonical_and_legacy_acp_names() {
        use crate::store::{agentloft_mcp_op, is_spawn_thread};

        assert!(is_spawn_thread(
            "mcp__agentloft__spawn_thread",
            "mcp__agentloft__spawn_thread"
        ));
        assert!(is_spawn_thread("Other", "@agentloft/spawn_thread"));
        assert!(is_spawn_thread(
            "Mcp_agentloft_spawn_thread",
            "Run mcp_agentloft_spawn_thread"
        ));
        assert!(!is_spawn_thread("Shell", "@agentloft/spawn_thread"));
        assert!(!is_spawn_thread("Other", "@other/spawn_thread"));
        assert_eq!(
            agentloft_mcp_op("Other", "@agentloft/wait_for_threads"),
            Some("wait_for_threads")
        );
        assert_eq!(
            agentloft_mcp_op("Mcp_agentloft_show_ui", "Run mcp_agentloft_show_ui"),
            Some("show_ui")
        );
    }
}

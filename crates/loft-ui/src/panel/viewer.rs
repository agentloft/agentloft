//! File viewer: syntax-highlighted code, rendered Markdown and HTML previews
//! (with a source toggle), images, office documents and PDFs (with notes for
//! the agent), and an external-open fallback.

use crate::panel::docs::{DocEvent, DocNote, DocPreview, doc_kind};
use crate::panel::page::PageView;
use crate::spinner::Spinner;
use crate::store::AppStore;
use crate::theme::Palette;
use gpui_kit::assets::IconName;
use gpui_kit::base::input::Rope;
use gpui_kit::component::input::{Editor, EditorState};
use gpui_kit::component::menu::ContextMenuExt as _;
use gpui_kit::component::text::{TextView, TextViewState};
use gpui_kit::component::{Icon, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    AppContext as _, AsyncWindowContext, Context, Entity, EventEmitter, Focusable as _, FontWeight,
    Image, ImageFormat, InteractiveElement as _, IntoElement, ObjectFit, ParentElement as _,
    Render, SharedString, StatefulInteractiveElement as _, Styled as _, StyledImage as _,
    Subscription, Task, WeakEntity, Window, div, img, prelude::FluentBuilder as _, px,
};
use loft_protocol::{FileContent, FsRoot, Request, Response};
use std::sync::Arc;

enum Content {
    Loading,
    Code(Entity<EditorState>),
    Markdown {
        preview: Entity<TextViewState>,
        /// The highlighted source, built the first time it's asked for.
        source: Option<Entity<EditorState>>,
        text: Arc<str>,
    },
    Html {
        preview: Entity<PageView>,
        /// The highlighted source, built the first time it's asked for.
        source: Option<Entity<EditorState>>,
        text: Arc<str>,
    },
    Image(Arc<Image>),
    /// A video or a sound, played (streamed) from where it is on this
    /// machine, however big.
    Media(std::path::PathBuf),
    Doc(Entity<DocPreview>),
    External(String),
    Error(String),
}

pub struct FileViewer {
    store: Entity<AppStore>,
    root: FsRoot,
    pub rel_path: String,
    abs_path: Option<String>,
    size: u64,
    truncated: bool,
    content: Content,
    show_source: bool,
    /// Highlighting the file that's about to be shown, off the main thread.
    pending: Option<Task<()>>,
    /// What `content` was made from: the length and a hash of the bytes.
    shown: Option<(usize, u64)>,
    /// Listening to the document shown: for notes left on it, and to draw
    /// the header again when it changes (its Annotate button comes and goes).
    doc_events: Vec<Subscription>,
    /// Inline editing state for relative text files inside the workspace.
    editing: bool,
    edit_state: Option<Entity<EditorState>>,
    edit_original: String,
    saving: bool,
    save_error: Option<String>,
}

/// What a viewer tells the panel.
pub enum ViewerEvent {
    /// A note left on the document it shows.
    Note(DocNote),
    /// The file was saved inline (changes view can refresh).
    Saved,
}

impl EventEmitter<ViewerEvent> for FileViewer {}

impl FileViewer {
    pub fn new(
        store: Entity<AppStore>,
        root: FsRoot,
        rel_path: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut this = Self {
            store,
            root,
            rel_path,
            abs_path: None,
            size: 0,
            truncated: false,
            content: Content::Loading,
            show_source: false,
            pending: None,
            shown: None,
            doc_events: Vec::new(),
            editing: false,
            edit_state: None,
            edit_original: String::new(),
            saving: false,
            save_error: None,
        };
        this.reload(window, cx);
        this
    }

    /// The document preview, when the file is one.
    pub fn doc(&self) -> Option<Entity<DocPreview>> {
        match &self.content {
            Content::Doc(doc) => Some(doc.clone()),
            _ => None,
        }
    }

    /// Close any daemon resources owned by this viewer (such as an HTML
    /// preview page).
    pub fn close(&mut self, cx: &mut Context<Self>) {
        if let Content::Html { preview, .. } = &self.content {
            preview.update(cx, |p, cx| p.close(cx));
        }
    }

    /// Re-read the file even if its bytes haven't changed, and reload any
    /// live HTML preview (for the header Reload button).
    fn force_reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.shown = None;
        self.reload(window, cx);
    }

    fn can_edit(&self) -> bool {
        if self.truncated || self.rel_path.starts_with('/') || self.rel_path.starts_with("~/") {
            return false;
        }
        matches!(
            self.content,
            Content::Code(_) | Content::Markdown { .. } | Content::Html { .. }
        )
    }

    fn current_text(&self, cx: &gpui_kit::App) -> Option<String> {
        match &self.content {
            Content::Code(editor) => Some(editor.read(cx).value().to_string()),
            Content::Markdown { text, .. } | Content::Html { text, .. } => Some(text.to_string()),
            _ => None,
        }
    }

    fn start_editing(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(text) = self.current_text(cx) else {
            return;
        };
        let lang = language_for(&self.rel_path).to_owned();
        let initial = text.clone();
        let state = cx.new(|cx| {
            let mut s = EditorState::new(window, cx)
                .language(lang)
                .line_number(true)
                .soft_wrap(false);
            s.set_value(initial, window, cx);
            s
        });
        let focus = state.read(cx).focus_handle(cx);
        window.focus(&focus, cx);
        self.edit_original = text;
        self.edit_state = Some(state);
        self.editing = true;
        self.save_error = None;
        cx.notify();
    }

    fn cancel_editing(&mut self, cx: &mut Context<Self>) {
        self.editing = false;
        self.edit_state = None;
        self.save_error = None;
        cx.notify();
    }

    fn save_editing(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = self.edit_state.clone() else {
            return;
        };
        if self.saving {
            return;
        }
        let Some(client) = self.store.read(cx).client() else {
            self.save_error = Some("Not connected to agentloftd.".into());
            cx.notify();
            return;
        };
        let content = editor.read(cx).value().to_string();
        let root = self.root.clone();
        let rel_path = self.rel_path.clone();
        self.saving = true;
        self.save_error = None;
        cx.notify();
        cx.spawn_in(
            window,
            async move |this: WeakEntity<Self>, cx: &mut AsyncWindowContext| {
                let res = client
                    .request(Request::WriteFile {
                        root,
                        rel_path,
                        content,
                    })
                    .await;
                let _ = this.update_in(cx, |this, window, cx| {
                    this.saving = false;
                    match res {
                        Ok(Response::Ok) => {
                            this.editing = false;
                            this.edit_state = None;
                            this.save_error = None;
                            this.force_reload(window, cx);
                            cx.emit(ViewerEvent::Saved);
                        }
                        Ok(other) => {
                            this.save_error = Some(format!("unexpected response: {other:?}"));
                        }
                        Err(err) => {
                            this.save_error = Some(err.message);
                        }
                    }
                    cx.notify();
                });
            },
        )
        .detach();
    }

    /// Where the file is, if it is a video or a sound that plays here.
    fn media(&self, cx: &Context<Self>) -> Option<std::path::PathBuf> {
        // Played from its file: here, or streamed by the daemon to the web
        // client. (A window on an SSH host has neither, yet.)
        if !crate::video::plays(std::path::Path::new(&self.rel_path))
            || self.store.read(cx).remote().is_some()
        {
            return None;
        }
        let cwd = match &self.root {
            FsRoot::Thread(thread) => self.store.read(cx).thread_cwd(thread, cx),
            FsRoot::Project(_) => None,
        };
        let relative = !self.rel_path.starts_with('/') && !self.rel_path.starts_with("~/");
        if relative && cwd.is_none() {
            return None;
        }
        crate::items::local_image_path(&self.rel_path, &cwd.unwrap_or_default())
    }

    pub fn reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // A video or a sound is played from its file: nothing of it is
        // read here (so it has no size limit).
        if let Some(path) = self.media(cx) {
            self.size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            self.abs_path = Some(path.to_string_lossy().into_owned());
            self.truncated = false;
            if !matches!(&self.content, Content::Media(showing) if *showing == path) {
                self.content = Content::Media(path);
                self.shown = None;
                cx.notify();
            }
            return;
        }
        let Some(client) = self.store.read(cx).client() else {
            self.content = Content::Error("Not connected to agentloftd.".into());
            self.shown = None;
            cx.notify();
            return;
        };
        // A file outside the thread's folder is asked for by its own path.
        let anywhere = self.rel_path.starts_with('/') || self.rel_path.starts_with("~/");
        let (root, rel_path) = (self.root.clone(), self.rel_path.clone());
        let ask = move |offset: u64| {
            if anywhere {
                Request::ReadPath {
                    path: rel_path.clone(),
                    thread_id: match &root {
                        FsRoot::Thread(thread) => Some(thread.clone()),
                        FsRoot::Project(_) => None,
                    },
                    offset,
                }
            } else {
                Request::ReadFile {
                    root: root.clone(),
                    rel_path: rel_path.clone(),
                    offset,
                }
            }
        };
        // A document or a picture is no use in part: one answer holds only
        // so much of a file, so the rest is asked for, up to what a preview
        // reads at all.
        let whole = doc_kind(&self.rel_path).is_some()
            || image_format(&extension(&self.rel_path)).is_some();
        cx.spawn_in(
            window,
            async move |this: WeakEntity<Self>, cx: &mut AsyncWindowContext| {
                let mut result = client.request(ask(0)).await;
                if whole && let Ok(Response::File { file }) = &mut result {
                    while file.truncated && file.size <= loft_docs::MAX_FILE_BYTES {
                        let next = file.bytes.0.len() as u64;
                        match client.request(ask(next)).await {
                            // A daemon that cannot start anywhere but the
                            // beginning answers from 0: leave it cut short.
                            Ok(Response::File { file: more })
                                if more.offset == next && !more.bytes.0.is_empty() =>
                            {
                                file.bytes.0.extend(more.bytes.0);
                                file.truncated = more.truncated;
                            }
                            _ => break,
                        }
                    }
                }
                let _ = this.update_in(cx, |this, window, cx| match result {
                    Ok(Response::File { file }) => this.show(file, window, cx),
                    Ok(other) => {
                        this.content = Content::Error(format!("unexpected response: {other:?}"));
                        this.shown = None;
                        cx.notify();
                    }
                    Err(err) => {
                        this.content = Content::Error(err.message);
                        this.shown = None;
                        cx.notify();
                    }
                });
            },
        )
        .detach();
    }

    fn show(&mut self, file: FileContent, window: &mut Window, cx: &mut Context<Self>) {
        self.abs_path = Some(file.abs_path.clone());
        self.size = file.size;
        self.truncated = file.truncated;
        let ext = extension(&self.rel_path);
        let bytes = file.bytes.0;
        // Open tabs are read again after every turn, whether the turn
        // touched them or not. The same bytes are what is showing already:
        // making it all again would only lose the place it is scrolled to.
        let read = (bytes.len(), {
            use std::hash::{Hash as _, Hasher as _};
            let mut hasher = std::hash::DefaultHasher::new();
            bytes.hash(&mut hasher);
            hasher.finish()
        });
        if self.shown == Some(read) {
            return;
        }
        self.shown = Some(read);
        self.content = if let Some(format) = image_format(&ext) {
            Content::Image(Arc::new(Image::from_bytes(format, bytes)))
        } else if let Some(kind) = doc_kind(&self.rel_path) {
            let name = self.rel_path.clone();
            let doc = cx.new(|cx| DocPreview::new(kind, &name, bytes, window, cx));
            self.doc_events = vec![
                cx.subscribe(&doc, |_, _, event: &DocEvent, cx| {
                    let DocEvent::Note(note) = event;
                    cx.emit(ViewerEvent::Note(note.clone()));
                }),
                cx.observe(&doc, |_, _, cx| cx.notify()),
            ];
            Content::Doc(doc)
        } else if file.binary {
            Content::External(format!("Binary file ({}).", human_size(file.size)))
        } else {
            let text = String::from_utf8_lossy(&bytes).into_owned();
            if matches!(ext.as_str(), "md" | "markdown" | "mdx") {
                // Rendered first; the highlighted source only when asked for.
                let preview = cx.new(|cx| {
                    TextViewState::markdown(&text, cx)
                        .selectable(true)
                        .scrollable(true)
                });
                self.content = Content::Markdown {
                    preview,
                    source: None,
                    text: text.into(),
                };
                if self.show_source {
                    self.build_source(window, cx);
                }
                self.pending = None;
                cx.notify();
                return;
            }
            if is_html(&ext) {
                // Rendered first in the daemon's browser; source built on demand.
                let preview = if let Content::Html { preview, .. } = &self.content {
                    preview.update(cx, |p, cx| p.hard_reload(cx));
                    preview.clone()
                } else {
                    cx.new(|cx| {
                        PageView::for_file(
                            self.store.clone(),
                            self.root.clone(),
                            self.rel_path.clone(),
                            window,
                            cx,
                        )
                    })
                };
                self.content = Content::Html {
                    preview,
                    source: None,
                    text: text.into(),
                };
                if self.show_source {
                    self.build_source(window, cx);
                }
                self.pending = None;
                cx.notify();
                return;
            }
            let language = language_for(&self.rel_path);
            // Parse before showing, so the file appears already coloured
            // rather than plain and then repainted. The previous content stays
            // up meanwhile.
            let rope = Rope::from(text.as_str());
            let parse = cx.background_spawn(async move { preparse::parse(language, &rope) });
            self.pending = Some(cx.spawn_in(
                window,
                async move |this: WeakEntity<Self>, cx: &mut AsyncWindowContext| {
                    let highlighter = parse.await;
                    let _ = this.update_in(cx, |this, window, cx| {
                        let source = code_editor(language, &text, highlighter, window, cx);
                        this.content = Content::Code(source);
                        this.pending = None;
                        cx.notify();
                    });
                },
            ));
            return;
        };
        self.pending = None;
        cx.notify();
    }

    /// Highlight a previewable file's source (off the main thread) for the
    /// Source toggle.
    fn build_source(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (language, text) = match &self.content {
            Content::Markdown {
                source: None, text, ..
            } => ("markdown", text.clone()),
            Content::Html {
                source: None, text, ..
            } => ("html", text.clone()),
            _ => return,
        };
        let rope = Rope::from(&*text);
        let parse = cx.background_spawn(async move { preparse::parse(language, &rope) });
        self.pending = Some(cx.spawn_in(
            window,
            async move |this: WeakEntity<Self>, cx: &mut AsyncWindowContext| {
                let highlighter = parse.await;
                let _ = this.update_in(cx, |this, window, cx| {
                    let editor = code_editor(language, &text, highlighter, window, cx);
                    match &mut this.content {
                        Content::Markdown { source, .. } | Content::Html { source, .. } => {
                            *source = Some(editor);
                        }
                        _ => {}
                    }
                    this.pending = None;
                    cx.notify();
                });
            },
        ));
    }

    fn open_external(&self, cx: &mut Context<Self>) {
        if let Some(path) = &self.abs_path {
            cx.open_with_system(std::path::Path::new(path));
        }
    }

    fn reveal(&self, cx: &mut Context<Self>) {
        if let Some(path) = &self.abs_path {
            cx.reveal_path(std::path::Path::new(path));
        }
    }
}

fn code_editor(
    language: &str,
    text: &str,
    parsed: preparse::Parsed,
    window: &mut Window,
    cx: &mut Context<FileViewer>,
) -> Entity<EditorState> {
    let language = language.to_owned();
    let text = text.to_owned();
    cx.new(|cx| {
        let mut state = EditorState::new(window, cx)
            .language(language)
            .line_number(true)
            .soft_wrap(false);
        // In this order: setting the text makes the editor drop whatever
        // highlighter it has, and the parsed one handed over before that was
        // used for a moment and thrown away, the file then parsed again on
        // the main thread at the first paint.
        state.set_value(text, window, cx);
        preparse::install(&mut state, parsed, cx);
        state
    })
}

/// Highlighting a file before it is shown, so it appears already coloured.
/// That needs tree-sitter (the desktop build); the browser build's syntect
/// highlighter colours as the editor goes.
#[cfg(not(target_arch = "wasm32"))]
mod preparse {
    use gpui_kit::base::input::{
        FoldRange, HighlightStyleResolver, InputEdit, InputHighlighter, InputHighlighterFactory,
        Rope,
    };
    use gpui_kit::component::highlighter::SyntaxHighlighter;
    use gpui_kit::component::input::EditorState;
    use gpui_kit::{Context, HighlightStyle, SharedString, Window};
    use std::cell::RefCell;
    use std::ops::Range;
    use std::rc::Rc;

    pub(super) type Parsed = SyntaxHighlighter;

    pub(super) fn parse(language: &str, rope: &Rope) -> Parsed {
        let mut highlighter = SyntaxHighlighter::new(language);
        highlighter.update(None, rope, None);
        highlighter
    }

    /// Hand the editor the tree parsed in the background. If the editor ever
    /// drops its highlighter and asks again, the new one parses on first use.
    pub(super) fn install(state: &mut EditorState, parsed: Parsed, cx: &mut Context<EditorState>) {
        let ready = Rc::new(RefCell::new(Some(parsed)));
        let factory: InputHighlighterFactory = Rc::new(move |language| {
            let inner = ready
                .borrow_mut()
                .take()
                .unwrap_or_else(|| SyntaxHighlighter::new(language));
            Some(Box::new(Ready(inner)) as Box<dyn InputHighlighter>)
        });
        state.set_highlighter_factory(factory, cx);
    }

    /// A tree-sitter highlighter that's already parsed its text. The stock one
    /// parses for at most 2ms on the main thread, then shows the file plain and
    /// finishes in the background after a 150ms debounce.
    struct Ready(SyntaxHighlighter);

    impl InputHighlighter for Ready {
        fn language(&self) -> SharedString {
            self.0.language().clone()
        }

        fn update(
            &mut self,
            _edit: Option<InputEdit>,
            text: &Rope,
            _folding: bool,
            _window: &mut Window,
            _cx: &mut Context<EditorState>,
        ) {
            // The viewer is read-only, so the text only changes wholesale. When it
            // matches what was parsed this returns at once.
            self.0.update(None, text, None);
        }

        fn styles(
            &self,
            range: &Range<usize>,
            resolver: &dyn HighlightStyleResolver,
        ) -> Vec<(Range<usize>, HighlightStyle)> {
            self.0.styles(range, resolver)
        }

        fn fold_ranges(&self, _text: &Rope) -> Vec<FoldRange> {
            let Some(tree) = self.0.tree() else {
                return Vec::new();
            };
            // Named nodes spanning three or more lines fold; walk depth-first,
            // skipping the insides of nodes too short to fold.
            let mut ranges: Vec<FoldRange> = Vec::new();
            let mut cursor = tree.walk();
            if !cursor.goto_first_child() {
                return ranges;
            }
            'walk: loop {
                let node = cursor.node();
                let (start, end) = (node.start_position().row, node.end_position().row);
                let foldable = node.is_named() && end.saturating_sub(start) >= 2;
                if foldable {
                    ranges.push(FoldRange::new(start, end));
                    if cursor.goto_first_child() {
                        continue;
                    }
                }
                while !cursor.goto_next_sibling() {
                    if !cursor.goto_parent() || cursor.depth() == 0 {
                        break 'walk;
                    }
                }
            }
            ranges.sort_by_key(|r| r.start_line);
            ranges.dedup_by_key(|r| r.start_line);
            ranges
        }
    }
}

#[cfg(target_arch = "wasm32")]
mod preparse {
    use gpui_kit::Context;
    use gpui_kit::base::input::Rope;
    use gpui_kit::component::input::EditorState;

    pub(super) type Parsed = ();

    pub(super) fn parse(_language: &str, _rope: &Rope) -> Parsed {}

    pub(super) fn install(_: &mut EditorState, _: Parsed, _: &mut Context<EditorState>) {}
}

pub fn extension(path: &str) -> String {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default()
}

fn is_html(ext: &str) -> bool {
    matches!(ext, "html" | "htm")
}

fn image_format(ext: &str) -> Option<ImageFormat> {
    Some(match ext {
        "png" => ImageFormat::Png,
        "jpg" | "jpeg" => ImageFormat::Jpeg,
        "gif" => ImageFormat::Gif,
        "webp" => ImageFormat::Webp,
        "svg" => ImageFormat::Svg,
        "bmp" => ImageFormat::Bmp,
        "tif" | "tiff" => ImageFormat::Tiff,
        "ico" => ImageFormat::Ico,
        _ => return None,
    })
}

/// Map a file name to a gpui-kit highlighter language name.
pub fn language_for(path: &str) -> &'static str {
    let name = path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase();
    match name.as_str() {
        "makefile" | "gnumakefile" => return "make",
        "cmakelists.txt" => return "cmake",
        "dockerfile" | ".bashrc" | ".zshrc" | ".profile" | ".env" => return "bash",
        "cargo.lock" => return "toml",
        _ => {}
    }
    match extension(&name).as_str() {
        "rs" => "rust",
        "ts" | "mts" | "cts" => "typescript",
        "tsx" => "tsx",
        "js" | "mjs" | "cjs" | "jsx" => "javascript",
        "json" | "jsonc" | "json5" => "json",
        "toml" => "toml",
        "yaml" | "yml" => "yaml",
        "py" | "pyi" => "python",
        "go" => "go",
        "rb" => "ruby",
        "java" => "java",
        "kt" | "kts" => "kotlin",
        "swift" => "swift",
        "c" | "h" => "c",
        "cc" | "cpp" | "cxx" | "hpp" | "hh" | "hxx" => "cpp",
        "cs" => "csharp",
        "css" | "scss" => "css",
        "html" | "htm" => "html",
        "sh" | "bash" | "zsh" | "fish" => "bash",
        "sql" => "sql",
        "lua" => "lua",
        "php" => "php",
        "zig" => "zig",
        "ex" | "exs" => "elixir",
        "scala" => "scala",
        "proto" => "proto",
        "graphql" | "gql" => "graphql",
        "svelte" => "svelte",
        "astro" => "astro",
        "erb" => "erb",
        "ejs" => "ejs",
        "diff" | "patch" => "diff",
        "md" | "markdown" | "mdx" => "markdown",
        "cmake" => "cmake",
        "mk" => "make",
        _ => "text",
    }
}

pub fn human_size(bytes: u64) -> String {
    match bytes {
        0..=1023 => format!("{bytes} B"),
        1024..=1_048_575 => format!("{:.1} KB", bytes as f64 / 1024.0),
        _ => format!("{:.1} MB", bytes as f64 / 1_048_576.0),
    }
}

fn header_button(
    id: &'static str,
    icon: IconName,
    label: &'static str,
    p: &Palette,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    h_flex()
        .id(id)
        .gap_1()
        .px_2()
        .py(px(3.))
        .rounded(px(6.))
        .text_xs()
        .text_color(p.muted_foreground)
        .cursor_pointer()
        .hover(|d| d.bg(p.hover).text_color(p.foreground))
        .child(Icon::new(icon).xsmall())
        .child(label)
}

/// An icon-only header action, named in its tooltip.
fn header_icon(
    id: &'static str,
    icon: IconName,
    tooltip: &'static str,
    p: &Palette,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    div()
        .id(id)
        .flex_none()
        .p(px(5.))
        .rounded(px(6.))
        .text_color(p.muted_foreground)
        .cursor_pointer()
        .hover(|d| d.bg(p.hover).text_color(p.foreground))
        .child(Icon::new(icon).small())
        .tooltip(move |window, cx| {
            gpui_kit::component::tooltip::Tooltip::new(tooltip).build(window, cx)
        })
}

impl Render for FileViewer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::of(cx);
        let has_preview = matches!(
            self.content,
            Content::Markdown { .. } | Content::Html { .. }
        );
        let (dir, file) = match self.rel_path.rsplit_once('/') {
            Some((d, f)) => (format!("{d}/"), f.to_owned()),
            None => (String::new(), self.rel_path.clone()),
        };
        let name: SharedString = file.into();
        let header = h_flex()
            .h(px(36.))
            .flex_shrink_0()
            .px_3()
            .gap_1()
            .items_center()
            .border_b_1()
            .border_color(p.border)
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .text_xs()
                    .child(
                        div()
                            .flex_shrink(1.)
                            .min_w_0()
                            .truncate()
                            .text_color(p.faint_foreground)
                            .child(dir),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .font_weight(FontWeight::MEDIUM)
                            .child(name),
                    ),
            )
            .when(self.size > 0, |d| {
                d.child(
                    div()
                        .flex_none()
                        .text_xs()
                        .text_color(p.faint_foreground)
                        .child(human_size(self.size)),
                )
            })
            .when(self.editing, |d| {
                let dirty = self
                    .edit_state
                    .as_ref()
                    .is_some_and(|e| e.read(cx).value().as_ref() != self.edit_original.as_str());
                let saving = self.saving;
                d.child(
                    div()
                        .id("viewer-edit-cancel")
                        .px_2()
                        .py(px(3.))
                        .rounded(px(6.))
                        .text_xs()
                        .text_color(p.muted_foreground)
                        .cursor_pointer()
                        .hover(|d| d.bg(p.hover).text_color(p.foreground))
                        .child("Cancel")
                        .on_click(cx.listener(|this, _, _, cx| this.cancel_editing(cx))),
                )
                .child(
                    h_flex()
                        .id("viewer-edit-save")
                        .gap_1()
                        .items_center()
                        .px_2p5()
                        .py(px(3.))
                        .rounded(px(6.))
                        .bg(p.accent)
                        .text_color(p.accent_foreground)
                        .text_xs()
                        .font_weight(FontWeight::MEDIUM)
                        .cursor_pointer()
                        .hover(|d| d.opacity(0.9))
                        .child(if saving {
                            "Saving…"
                        } else if dirty {
                            "Save •"
                        } else {
                            "Save"
                        })
                        .on_click(cx.listener(|this, _, window, cx| this.save_editing(window, cx))),
                )
            })
            .when(!self.editing && self.can_edit(), |d| {
                d.child(
                    header_icon("edit-file", IconName::Pencil, "Edit file inline", &p).on_click(
                        cx.listener(|this, _, window, cx| this.start_editing(window, cx)),
                    ),
                )
            })
            .when(has_preview && !self.editing, |d| {
                d.child(
                    header_icon(
                        "preview-toggle",
                        if self.show_source {
                            IconName::Eye
                        } else {
                            IconName::Code
                        },
                        if self.show_source {
                            "Show preview"
                        } else {
                            "Show source"
                        },
                        &p,
                    )
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.show_source = !this.show_source;
                        if this.show_source {
                            this.build_source(window, cx);
                        }
                        cx.notify();
                    })),
                )
            })
            .when_some(self.doc().filter(|d| d.read(cx).can_find()), |d, doc| {
                let on = doc.read(cx).finding();
                d.child(
                    header_icon("find", IconName::Search, "Find in document", &p)
                        .when(on, |d| d.bg(p.accent.opacity(0.16)).text_color(p.accent))
                        .on_click(cx.listener(move |_, _, window, cx| {
                            doc.update(cx, |doc, cx| doc.set_finding(!on, window, cx));
                            cx.notify();
                        })),
                )
            })
            .when_some(
                self.doc().filter(|d| d.read(cx).can_annotate()),
                |d, doc| {
                    let on = doc.read(cx).annotating();
                    d.child(
                        header_icon(
                            "annotate",
                            loft_browser::ANNOTATE_ICON,
                            if on {
                                "Stop annotating"
                            } else {
                                "Annotate: click something or drag over an area to leave notes for the agent"
                            },
                            &p,
                        )
                        .when(on, |d| d.bg(p.accent.opacity(0.16)).text_color(p.accent))
                        .on_click(cx.listener(move |_, _, _, cx| {
                            doc.update(cx, |doc, cx| doc.set_annotating(!on, cx));
                            cx.notify();
                        })),
                    )
                },
            )
            .child(
                header_icon("reload", IconName::RefreshCw, "Reload", &p)
                    .on_click(cx.listener(|this, _, window, cx| this.force_reload(window, cx))),
            )
            // Finder and other apps are on the computer the file is on.
            .when(!self.store.read(cx).is_elsewhere(), |d| {
                d.child(
                    header_icon("reveal", IconName::FolderOpen, "Reveal in Finder", &p)
                        .on_click(cx.listener(|this, _, _, cx| this.reveal(cx))),
                )
                .child(
                    header_icon(
                        "external",
                        IconName::ExternalLink,
                        "Open with default app",
                        &p,
                    )
                    .on_click(cx.listener(|this, _, _, cx| this.open_external(cx))),
                )
            });

        let body = if self.editing
            && let Some(editor) = &self.edit_state
        {
            v_flex()
                .flex_1()
                .min_h_0()
                .on_key_down(
                    cx.listener(|this, ev: &gpui_kit::KeyDownEvent, window, cx| {
                        if ev.keystroke.modifiers.secondary(cx) && ev.keystroke.key == "s" {
                            cx.stop_propagation();
                            this.save_editing(window, cx);
                        } else if ev.keystroke.key == "escape" {
                            cx.stop_propagation();
                            this.cancel_editing(cx);
                        }
                    }),
                )
                .when_some(self.save_error.clone(), |d, err| {
                    d.child(
                        div()
                            .px_3()
                            .py_1p5()
                            .text_xs()
                            .text_color(p.danger)
                            .bg(p.danger.opacity(0.08))
                            .border_b_1()
                            .border_color(p.border)
                            .child(err),
                    )
                })
                .child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .child(Editor::new(editor).readonly(false).bordered(false).h_full()),
                )
                .into_any_element()
        } else {
            match &self.content {
                Content::Loading => v_flex()
                    .flex_1()
                    .items_center()
                    .justify_center()
                    .child(Spinner::new().color(p.muted_foreground))
                    .into_any_element(),
                Content::Code(editor) => div()
                    .flex_1()
                    .min_h_0()
                    .child(Editor::new(editor).readonly(true).bordered(false).h_full())
                    .into_any_element(),
                Content::Markdown {
                    preview, source, ..
                } => match (self.show_source, source) {
                    (true, Some(source)) => div()
                        .flex_1()
                        .min_h_0()
                        .child(Editor::new(source).readonly(true).bordered(false).h_full())
                        .into_any_element(),
                    (true, None) => v_flex()
                        .flex_1()
                        .items_center()
                        .justify_center()
                        .child(Spinner::new().color(p.muted_foreground))
                        .into_any_element(),
                    // Pinned to the panel's size so a long document scrolls
                    // inside it instead of stretching the window's layout.
                    (false, _) => div()
                        .flex_1()
                        .min_h_0()
                        .relative()
                        .child(
                            div().absolute().inset_0().px_6().py_4().child(
                                TextView::new(preview)
                                    // A repository's Markdown: its links are
                                    // its author's, not the user's.
                                    .on_link_click(|url, _, _, cx| {
                                        crate::file_links::open_outside(url, cx)
                                    })
                                    .selectable(true)
                                    .scrollable(true)
                                    .size_full(),
                            ),
                        )
                        .into_any_element(),
                },
                Content::Html {
                    preview, source, ..
                } => match (self.show_source, source) {
                    (true, Some(source)) => div()
                        .flex_1()
                        .min_h_0()
                        .child(Editor::new(source).readonly(true).bordered(false).h_full())
                        .into_any_element(),
                    (true, None) => v_flex()
                        .flex_1()
                        .items_center()
                        .justify_center()
                        .child(Spinner::new().color(p.muted_foreground))
                        .into_any_element(),
                    (false, _) => div()
                        .flex_1()
                        .min_h_0()
                        .relative()
                        .child(div().absolute().inset_0().child(preview.clone()))
                        .into_any_element(),
                },
                Content::Image(image) => div()
                    .id("viewer-image")
                    .context_menu(crate::image_preview::menu(match &self.abs_path {
                        // Copied and saved from its file, if that is here.
                        Some(path) if !self.store.read(cx).is_elsewhere() => {
                            crate::image_preview::Pic::file(path.into(), None)
                        }
                        _ => crate::image_preview::Pic::Loaded {
                            image: image.clone(),
                            name: self
                                .rel_path
                                .rsplit('/')
                                .next()
                                .unwrap_or("image")
                                .to_owned(),
                        },
                    }))
                    .flex_1()
                    .min_h_0()
                    .p_4()
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(p.muted)
                    .child(
                        img(crate::pictures::image(image.clone(), None))
                            .max_w_full()
                            .max_h_full()
                            .object_fit(ObjectFit::Contain),
                    )
                    .into_any_element(),
                Content::Doc(doc) => div()
                    .flex_1()
                    .min_h_0()
                    .relative()
                    .child(div().absolute().inset_0().child(doc.clone()))
                    .into_any_element(),
                Content::Media(path) => div()
                    .flex_1()
                    .min_h_0()
                    .p_4()
                    .child(crate::video::player_filling(
                        SharedString::from("viewer-video"),
                        path.clone(),
                        window,
                        cx,
                    ))
                    .into_any_element(),
                Content::External(reason) => v_flex()
                    .flex_1()
                    .items_center()
                    .justify_center()
                    .gap_3()
                    .text_sm()
                    .text_color(p.muted_foreground)
                    .child(Icon::new(IconName::File).large())
                    .child(reason.clone())
                    .when(!self.store.read(cx).is_elsewhere(), |d| {
                        d.child(
                            header_button(
                                "external-big",
                                IconName::ExternalLink,
                                "Open with default app",
                                &p,
                            )
                            .on_click(cx.listener(|this, _, _, cx| this.open_external(cx))),
                        )
                    })
                    .into_any_element(),
                Content::Error(err) => v_flex()
                    .flex_1()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .px_6()
                    .text_sm()
                    .text_color(p.danger)
                    .child(Icon::new(IconName::CircleAlert).large())
                    .child(err.clone())
                    .into_any_element(),
            }
        };
        v_flex()
            .size_full()
            .min_h_0()
            .overflow_hidden()
            .child(header)
            // (Nothing of a binary file is shown: how much was read is no
            // matter.)
            .when(
                self.truncated && !matches!(self.content, Content::External(_)),
                |d| {
                    d.child(
                        div()
                            .px_3()
                            .py_1()
                            .text_xs()
                            .bg(p.warning_soft)
                            .text_color(p.warning)
                            .child("Large file — showing the first 10 MB."),
                    )
                },
            )
            .child(body)
            .font_weight(FontWeight::NORMAL)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn languages_by_name_and_extension() {
        assert_eq!(language_for("src/main.rs"), "rust");
        assert_eq!(language_for("web/App.TSX"), "tsx");
        assert_eq!(language_for("Makefile"), "make");
        assert_eq!(language_for("notes.unknown"), "text");
        assert_eq!(human_size(2048), "2.0 KB");
        assert!(is_html(&extension("index.html")));
        assert!(is_html(&extension("nested/page.HTM")));
        assert!(!is_html(&extension("notes.md")));
        assert!(!is_html(&extension("data.xml")));
    }
}

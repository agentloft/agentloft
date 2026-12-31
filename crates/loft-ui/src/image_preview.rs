//! Images anywhere in the app: click for a large preview, right-click to
//! copy, save or open them.

use crate::press::ClaimsPress as _;
use crate::theme::Palette;
use gpui_kit::assets::IconName;
use gpui_kit::component::menu::{ContextMenuExt as _, PopupMenu, PopupMenuItem};
use gpui_kit::component::{Disableable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, ClipboardItem, Context, Image, InteractiveElement as _,
    IntoElement, ObjectFit, ParentElement as _, SharedString, StatefulInteractiveElement as _,
    Styled as _, StyledImage as _, Window, div, img, px,
};
use std::path::PathBuf;
use std::sync::Arc;

/// An image to show: already in memory, or a file on disk.
#[derive(Clone)]
pub enum Pic {
    Loaded {
        image: Arc<Image>,
        name: String,
    },
    /// `thread`: the thread whose image it is (one on another computer
    /// is fetched from its daemon).
    File {
        path: PathBuf,
        name: String,
        thread: Option<loft_protocol::ThreadId>,
    },
}

impl Pic {
    /// A file, titled by its file name.
    pub fn file(path: PathBuf, thread: Option<loft_protocol::ThreadId>) -> Self {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "image".into());
        Pic::File { path, name, thread }
    }

    pub fn name(&self) -> String {
        match self {
            Pic::Loaded { name, .. } | Pic::File { name, .. } => name.clone(),
        }
    }

    fn bytes(&self) -> Option<Vec<u8>> {
        match self {
            Pic::Loaded { image, .. } => Some(image.bytes().to_vec()),
            Pic::File { path, .. } => std::fs::read(path).ok(),
        }
    }

    fn image(&self) -> Option<Arc<Image>> {
        match self {
            Pic::Loaded { image, .. } => Some(image.clone()),
            Pic::File { path, .. } => {
                let format = crate::attachments::format_for_path(path)?;
                Some(Arc::new(Image::from_bytes(
                    format,
                    std::fs::read(path).ok()?,
                )))
            }
        }
    }

    /// Width over height, when it can be told from here.
    pub fn ratio(&self) -> Option<f32> {
        match self {
            Pic::Loaded { image, .. } => {
                let size = imagesize::blob_size(image.bytes()).ok()?;
                (size.width > 0 && size.height > 0).then(|| size.width as f32 / size.height as f32)
            }
            Pic::File { path, thread, .. } => crate::host::image_ratio(path, thread.as_ref()),
        }
    }

    /// `fit`: the box it fills, for a thumbnail.
    fn element(&self, fit: Option<gpui_kit::Size<gpui_kit::Pixels>>) -> gpui_kit::Img {
        match self {
            Pic::Loaded { image, .. } => img(crate::pictures::image(image.clone(), fit)),
            Pic::File { path, thread, .. } => {
                img(crate::host::image_or_blank(path, thread.as_ref(), fit))
            }
        }
    }
}

/// Put the image on the clipboard.
pub fn copy(pic: &Pic, cx: &mut App) {
    if let Some(image) = pic.image() {
        cx.write_to_clipboard(ClipboardItem::new_image(&image));
    }
}

/// Ask where to save a copy, then write it.
pub fn save_as(pic: Pic, cx: &mut App) {
    let dir = std::env::home_dir()
        .map(|h| h.join("Downloads"))
        .filter(|d| d.is_dir())
        .or_else(std::env::home_dir)
        .unwrap_or_else(|| PathBuf::from("/"));
    let rx = cx.prompt_for_new_path(&dir, Some(&pic.name()));
    cx.spawn(async move |_| {
        if let Ok(Ok(Some(path))) = rx.await
            && let Some(bytes) = pic.bytes()
        {
            let _ = std::fs::write(path, bytes);
        }
    })
    .detach();
}

/// The right-click menu for an image.
pub fn menu(
    pic: Pic,
) -> impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + 'static {
    move |menu, _, _| {
        let (a, b, c) = (pic.clone(), pic.clone(), pic.clone());
        let mut menu = menu
            .item(
                PopupMenuItem::new("Open Preview")
                    .icon(IconName::Maximize2)
                    .on_click(move |_, window, cx| open(a.clone(), window, cx)),
            )
            .item(
                PopupMenuItem::new("Copy Image")
                    .icon(IconName::Copy)
                    .on_click(move |_, window, cx| {
                        copy(&b, cx);
                        // The menu closes at once: say so in a toast.
                        use gpui_kit::component::WindowExt as _;
                        use gpui_kit::component::notification::{Notification, NotificationType};
                        window.push_notification(
                            Notification::new()
                                .message("Image copied")
                                .with_type(NotificationType::Success),
                            cx,
                        );
                    }),
            )
            .item(
                PopupMenuItem::new("Save Image As…")
                    .icon(IconName::Download)
                    .on_click(move |_, _, cx| save_as(c.clone(), cx)),
            );
        if let Pic::File { path, .. } = &pic {
            let path = path.clone();
            menu = menu.separator().item(
                PopupMenuItem::new("Open in Default App")
                    .icon(IconName::ExternalLink)
                    .on_click(move |_, _, cx| cx.open_with_system(&path)),
            );
        }
        menu
    }
}

/// The image, large, in a dialog.
pub fn open(pic: Pic, window: &mut Window, cx: &mut App) {
    open_gallery(vec![pic], 0, window, cx);
}

/// Several images in a dialog, starting at `start`: ← and → (or the arrows
/// and the strip of thumbnails) go through them; each can be zoomed (pinch,
/// ⌘-scroll, double-click, the buttons, `+` `-` `0`) and dragged about.
pub fn open_gallery(pics: Vec<Pic>, start: usize, window: &mut Window, cx: &mut App) {
    use gpui_kit::component::WindowExt as _;
    if pics.is_empty() {
        return;
    }
    let gallery = cx.new(|cx| Gallery::new(pics, start, cx));
    window.open_dialog(cx, {
        let gallery = gallery.clone();
        move |dialog, window, _| {
            let viewport = window.viewport_size();
            dialog
                .centered()
                .w(px((f32::from(viewport.width) * 0.92).clamp(280., 1800.)))
                .p_0()
                .overflow_hidden()
                .close_button(false)
                .child(gallery.clone())
        }
    });
    // The dialog took the focus; the keys are the gallery's.
    let focus = gallery.read(cx).focus.clone();
    focus.focus(window, cx);
}

/// How far in a picture can be zoomed, from fitting the stage.
const MAX_ZOOM: f32 = 12.;
/// Each step of the buttons and keys.
const ZOOM_STEP: f32 = 1.5;
/// Thumbnails along the bottom, when there are several.
const STRIP_HEIGHT: f32 = 56.;

struct Gallery {
    pics: Vec<Pic>,
    ix: usize,
    /// 1 = the whole picture fits the stage.
    zoom: f32,
    /// How far the picture's centre is from the stage's.
    pan: gpui_kit::Point<gpui_kit::Pixels>,
    /// A drag going on: where it began and the pan then.
    drag: Option<(
        gpui_kit::Point<gpui_kit::Pixels>,
        gpui_kit::Point<gpui_kit::Pixels>,
    )>,
    /// Where the stage was drawn (to zoom around the pointer).
    stage: std::rc::Rc<std::cell::Cell<Option<gpui_kit::Bounds<gpui_kit::Pixels>>>>,
    focus: gpui_kit::FocusHandle,
}

impl Gallery {
    fn new(pics: Vec<Pic>, start: usize, cx: &mut Context<Self>) -> Self {
        Self {
            ix: start.min(pics.len().saturating_sub(1)),
            pics,
            zoom: 1.,
            pan: gpui_kit::Point::default(),
            drag: None,
            stage: Default::default(),
            focus: cx.focus_handle(),
        }
    }

    fn show(&mut self, ix: usize, cx: &mut Context<Self>) {
        if ix < self.pics.len() && ix != self.ix {
            self.ix = ix;
            self.zoom = 1.;
            self.pan = gpui_kit::Point::default();
            self.drag = None;
            cx.notify();
        }
    }

    fn step(&mut self, forward: bool, cx: &mut Context<Self>) {
        let n = self.pics.len();
        if n > 1 {
            let ix = if forward {
                (self.ix + 1) % n
            } else {
                (self.ix + n - 1) % n
            };
            self.show(ix, cx);
        }
    }

    /// The size the picture has at zoom 1 (fitting the stage), and the
    /// stage's: the picture's shape when it is known, else the stage's.
    fn fitted(&self) -> Option<(gpui_kit::Size<f32>, gpui_kit::Bounds<gpui_kit::Pixels>)> {
        let stage = self.stage.get()?;
        let (w, h) = (f32::from(stage.size.width), f32::from(stage.size.height));
        if w <= 0. || h <= 0. {
            return None;
        }
        let size = match self.pics[self.ix].ratio() {
            Some(r) if r > w / h => gpui_kit::size(w, w / r),
            Some(r) => gpui_kit::size(h * r, h),
            None => gpui_kit::size(w, h),
        };
        Some((size, stage))
    }

    /// Keep the picture over the stage: it may only move as far as it is
    /// larger than the stage.
    fn clamp_pan(&mut self) {
        let Some((fit, stage)) = self.fitted() else {
            return;
        };
        let room = |shown: f32, stage: f32| ((shown - stage) / 2.).max(0.);
        let rx = room(fit.width * self.zoom, f32::from(stage.size.width));
        let ry = room(fit.height * self.zoom, f32::from(stage.size.height));
        self.pan.x = px(f32::from(self.pan.x).clamp(-rx, rx));
        self.pan.y = px(f32::from(self.pan.y).clamp(-ry, ry));
    }

    /// Zoom to `zoom`, keeping the point under `at` (a window point; the
    /// stage's centre if `None`) where it is.
    fn zoom_to(
        &mut self,
        zoom: f32,
        at: Option<gpui_kit::Point<gpui_kit::Pixels>>,
        cx: &mut Context<Self>,
    ) {
        let zoom = zoom.clamp(1., MAX_ZOOM);
        if (zoom - self.zoom).abs() < f32::EPSILON {
            return;
        }
        if let (Some(at), Some(stage)) = (at, self.stage.get()) {
            // The pointer, from the stage's centre.
            let c = stage.center();
            let (ax, ay) = (f32::from(at.x - c.x), f32::from(at.y - c.y));
            let k = zoom / self.zoom;
            self.pan.x = px(ax - (ax - f32::from(self.pan.x)) * k);
            self.pan.y = px(ay - (ay - f32::from(self.pan.y)) * k);
        } else {
            self.pan *= zoom / self.zoom;
        }
        self.zoom = zoom;
        if zoom <= 1. {
            self.pan = gpui_kit::Point::default();
        }
        self.clamp_pan();
        cx.notify();
    }

    fn on_key(&mut self, event: &gpui_kit::KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let m = &event.keystroke.modifiers;
        if m.alt || m.shift && event.keystroke.key != "+" {
            return;
        }
        match event.keystroke.key.as_str() {
            "left" | "up" | "pageup" => self.step(false, cx),
            "right" | "down" | "pagedown" | "space" => self.step(true, cx),
            "home" => self.show(0, cx),
            "end" => self.show(self.pics.len() - 1, cx),
            "=" | "+" => self.zoom_to(self.zoom * ZOOM_STEP, None, cx),
            "-" => self.zoom_to(self.zoom / ZOOM_STEP, None, cx),
            "0" => self.zoom_to(1., None, cx),
            _ => return,
        }
        cx.stop_propagation();
    }

    fn on_scroll(
        &mut self,
        event: &gpui_kit::ScrollEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let delta = event.delta.pixel_delta(window.line_height());
        if event.modifiers.platform || event.modifiers.control {
            // ⌘-scroll (or a mouse wheel with Ctrl) zooms where it points.
            let k = (-f32::from(delta.y) / 240.).exp();
            self.zoom_to(self.zoom * k, Some(event.position), cx);
        } else if self.zoom > 1. {
            self.pan += delta;
            self.clamp_pan();
            cx.notify();
        } else {
            return;
        }
        cx.stop_propagation();
    }

    fn on_pinch(&mut self, event: &gpui_kit::PinchEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.zoom_to(self.zoom * (1. + event.delta), Some(event.position), cx);
        cx.stop_propagation();
    }

    fn on_press(
        &mut self,
        event: &gpui_kit::MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        gpui_kit::component::GlobalState::suppress_text_selection(cx);
        self.focus.focus(window, cx);
        if event.click_count == 2 {
            // Double-click: in to where it points, or back to fitting.
            let zoom = if self.zoom > 1. { 1. } else { 3. };
            self.zoom_to(zoom, Some(event.position), cx);
            self.drag = None;
        } else if self.zoom > 1. {
            self.drag = Some((event.position, self.pan));
        }
    }

    fn on_move(
        &mut self,
        event: &gpui_kit::MouseMoveEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((from, pan)) = self.drag else {
            return;
        };
        if !event.dragging() {
            self.drag = None;
            cx.notify();
            return;
        }
        self.pan = pan + (event.position - from);
        self.clamp_pan();
        cx.notify();
    }

    fn on_release(&mut self, _: &gpui_kit::MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.drag.take().is_some() {
            cx.notify();
        }
    }

    fn render_stage(&self, height: f32, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let pic = &self.pics[self.ix];
        let stage = self.stage.clone();
        // The picture's box: its fitted size times the zoom, about the
        // stage's centre plus the pan. Before the stage has been measured,
        // it fills the stage.
        let shown = self.fitted().map(|(fit, stage)| {
            let (w, h) = (fit.width * self.zoom, fit.height * self.zoom);
            let left = (f32::from(stage.size.width) - w) / 2. + f32::from(self.pan.x);
            let top = (f32::from(stage.size.height) - h) / 2. + f32::from(self.pan.y);
            (left, top, w, h)
        });
        let picture = match shown {
            Some((left, top, w, h)) => div()
                .absolute()
                .left(px(left))
                .top(px(top))
                .w(px(w))
                .h(px(h)),
            None => div().absolute().inset_0(),
        }
        .child(pic.element(None).size_full().object_fit(ObjectFit::Contain));
        let zoomed = self.zoom > 1.;
        let grabbing = self.drag.is_some();
        let many = self.pics.len() > 1;
        let arrow = |id: &'static str, icon: IconName, forward: bool| {
            div()
                .id(id)
                .absolute()
                .top(px(height / 2. - 20.))
                .when(forward, |d| d.right(px(12.)))
                .when(!forward, |d| d.left(px(12.)))
                .size(px(40.))
                .rounded_full()
                .flex()
                .items_center()
                .justify_center()
                .bg(p.background.opacity(0.82))
                .border_1()
                .border_color(p.border)
                .text_color(p.foreground)
                .cursor_pointer()
                .hover(|d| d.bg(p.background))
                .claims_press()
                .child(gpui_kit::component::Icon::new(icon).small())
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.step(forward, cx);
                }))
        };
        div()
            .id("gallery-stage")
            .relative()
            .w_full()
            .h(px(height))
            .overflow_hidden()
            .bg(p.muted)
            .when(zoomed, |d| {
                d.cursor(if grabbing {
                    gpui_kit::CursorStyle::ClosedHand
                } else {
                    gpui_kit::CursorStyle::OpenHand
                })
            })
            .when(!zoomed, |d| d.cursor(gpui_kit::CursorStyle::Arrow))
            .on_scroll(cx.listener(Self::on_scroll))
            .on_pinch(cx.listener(Self::on_pinch))
            .on_mouse_down(gpui_kit::MouseButton::Left, cx.listener(Self::on_press))
            .on_mouse_move(cx.listener(Self::on_move))
            .on_mouse_up(gpui_kit::MouseButton::Left, cx.listener(Self::on_release))
            .on_mouse_up_out(gpui_kit::MouseButton::Left, cx.listener(Self::on_release))
            .context_menu(menu(pic.clone()))
            .child(
                gpui_kit::canvas(move |bounds, _, _| stage.set(Some(bounds)), |_, _, _, _| {})
                    .absolute()
                    .size_full(),
            )
            .child(picture)
            .when(many, |d| {
                d.child(arrow("gallery-prev", IconName::ChevronLeft, false))
                    .child(arrow("gallery-next", IconName::ChevronRight, true))
            })
    }

    fn render_strip(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let mut strip = h_flex()
            .id("gallery-strip")
            .w_full()
            .h(px(STRIP_HEIGHT + 16.))
            .px_3()
            .gap_2()
            .items_center()
            .justify_center()
            .overflow_x_scroll();
        for (ix, pic) in self.pics.iter().enumerate() {
            let current = ix == self.ix;
            let w = pic.ratio().map_or(STRIP_HEIGHT, |r| {
                (STRIP_HEIGHT * r).clamp(32., STRIP_HEIGHT * 2.)
            });
            strip = strip.child(
                div()
                    .id(("gallery-thumb", ix))
                    .flex_none()
                    .h(px(STRIP_HEIGHT))
                    .w(px(w))
                    .rounded(px(6.))
                    .overflow_hidden()
                    .border_2()
                    .border_color(if current { p.accent } else { p.border })
                    .when(!current, |d| d.opacity(0.7).hover(|d| d.opacity(1.)))
                    .cursor_pointer()
                    .claims_press()
                    .child(
                        pic.element(Some(gpui_kit::size(px(w), px(STRIP_HEIGHT))))
                            .size_full()
                            .object_fit(ObjectFit::Cover),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| this.show(ix, cx))),
            );
        }
        strip
    }

    fn render_bar(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        use gpui_kit::component::button::{Button, ButtonVariants as _};
        let pic = self.pics[self.ix].clone();
        let n = self.pics.len();
        let zoom_button = |id: &'static str, icon: IconName, factor: f32, enabled: bool| {
            Button::new(id)
                .cursor_pointer()
                .small()
                .ghost()
                .icon(icon)
                .disabled(!enabled)
                .on_click(
                    cx.listener(move |this, _, _, cx| this.zoom_to(this.zoom * factor, None, cx)),
                )
        };
        let (copy_pic, save_pic) = (pic.clone(), pic.clone());
        let file = match &pic {
            Pic::File { path, thread, .. }
                if !crate::host::IS_WEB
                    && !thread
                        .as_ref()
                        .is_some_and(crate::host::thread_is_elsewhere) =>
            {
                Some(path.clone())
            }
            _ => None,
        };
        h_flex()
            .w_full()
            .h(px(44.))
            .px_3()
            .gap_2()
            .items_center()
            .border_b_1()
            .border_color(p.border)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_sm()
                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                    .text_color(p.foreground)
                    .child(pic.name()),
            )
            .when(n > 1, |d| {
                d.child(
                    div()
                        .flex_none()
                        .text_xs()
                        .text_color(p.muted_foreground)
                        .child(format!("{} of {n}", self.ix + 1)),
                )
            })
            .child(div().w(px(8.)))
            .child(zoom_button(
                "gallery-zoom-out",
                IconName::ZoomOut,
                1. / ZOOM_STEP,
                self.zoom > 1.,
            ))
            .child(
                div()
                    .id("gallery-fit")
                    .flex_none()
                    .w(px(48.))
                    .text_center()
                    .text_xs()
                    .text_color(p.muted_foreground)
                    .rounded(px(4.))
                    .when(self.zoom > 1., |d| {
                        d.cursor_pointer()
                            .hover(|d| d.text_color(p.foreground).bg(p.hover))
                    })
                    .claims_press()
                    .child(if self.zoom > 1. {
                        format!("{:.0}%", self.zoom * 100.)
                    } else {
                        "Fit".into()
                    })
                    .on_click(cx.listener(|this, _, _, cx| this.zoom_to(1., None, cx))),
            )
            .child(zoom_button(
                "gallery-zoom-in",
                IconName::ZoomIn,
                ZOOM_STEP,
                self.zoom < MAX_ZOOM,
            ))
            .child(div().w(px(8.)))
            .child({
                let copied = crate::items::just_copied("image-copy");
                Button::new("image-copy")
                    .cursor_pointer()
                    .small()
                    .ghost()
                    .icon(if copied {
                        IconName::Check
                    } else {
                        IconName::Copy
                    })
                    .tooltip(if copied { "Copied" } else { "Copy Image" })
                    .on_click(move |_, window, cx| {
                        copy(&copy_pic, cx);
                        crate::items::mark_copied("image-copy".into(), window, cx);
                    })
            })
            .child(
                Button::new("image-save")
                    .cursor_pointer()
                    .small()
                    .ghost()
                    .icon(IconName::Download)
                    .tooltip("Save Image As…")
                    .on_click(move |_, _, cx| save_as(save_pic.clone(), cx)),
            )
            .when_some(file, |d, path| {
                d.child(
                    Button::new("image-open")
                        .cursor_pointer()
                        .small()
                        .ghost()
                        .icon(IconName::ExternalLink)
                        .tooltip("Open in Default App")
                        .on_click(move |_, _, cx| cx.open_with_system(&path)),
                )
            })
            .child(
                Button::new("image-close")
                    .cursor_pointer()
                    .small()
                    .ghost()
                    .icon(IconName::Close)
                    .tooltip("Close")
                    .on_click(|_, window, cx| {
                        use gpui_kit::component::WindowExt as _;
                        window.close_dialog(cx);
                    }),
            )
    }
}

impl gpui_kit::Render for Gallery {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::of(cx);
        let many = self.pics.len() > 1;
        // The stage takes what the window leaves after the bar and strip.
        let chrome = 44. + if many { STRIP_HEIGHT + 16. } else { 0. };
        let height = (f32::from(window.viewport_size().height) * 0.9 - chrome).max(200.);
        v_flex()
            .id("gallery")
            .key_context("ImageGallery")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key))
            .w_full()
            .child(self.render_bar(&p, cx))
            .child(self.render_stage(height, &p, cx))
            .when(many, |d| d.child(self.render_strip(&p, cx)))
    }
}

/// The pictures a tool answered with, side by side under it: each opens
/// the gallery of all of them.
pub fn strip(id: impl Into<SharedString>, pics: Vec<Pic>, p: &Palette) -> AnyElement {
    /// How tall each picture is; width follows its shape.
    const HEIGHT: f32 = 120.;
    /// More than this and the last says how many more there are.
    const SHOWN: usize = 6;
    let id: SharedString = id.into();
    let pics = std::rc::Rc::new(pics);
    let mut row = h_flex().flex_wrap().gap_2().py_1();
    let more = pics.len().saturating_sub(SHOWN);
    for (ix, pic) in pics.iter().enumerate().take(SHOWN) {
        let w = pic
            .ratio()
            .map_or(HEIGHT * 4. / 3., |r| (HEIGHT * r).clamp(48., HEIGHT * 2.4));
        let all = pics.clone();
        let last = more > 0 && ix + 1 == SHOWN;
        row = row.child(
            div()
                .id(SharedString::from(format!("{id}-{ix}")))
                .relative()
                .flex_none()
                .h(px(HEIGHT))
                .w(px(w))
                .rounded(px(10.))
                .overflow_hidden()
                .border_1()
                .border_color(p.border)
                .bg(p.muted)
                .cursor_pointer()
                .hover(|d| d.border_color(p.muted_foreground))
                .child(
                    pic.element(Some(gpui_kit::size(px(w), px(HEIGHT))))
                        .size_full()
                        .object_fit(ObjectFit::Cover),
                )
                .when(last, |d| {
                    d.child(
                        div()
                            .absolute()
                            .inset_0()
                            .flex()
                            .items_center()
                            .justify_center()
                            .bg(gpui_kit::black().opacity(0.5))
                            .text_color(gpui_kit::white())
                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                            .child(format!("+{more}")),
                    )
                })
                .on_click(move |_, window, cx| open_gallery(all.to_vec(), ix, window, cx))
                .context_menu(menu(pic.clone())),
        );
    }
    row.into_any_element()
}

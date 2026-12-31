//! Pictures from files and downloads, decoded for as long as they are of use.
//!
//! GPUI keeps every picture an `img` ever showed until the app quits, twice
//! over: decoded, and as a texture, both at the size it was taken. Agents
//! take screenshots all day, and a 2560×1440 one is 14 MB each way however
//! small it is drawn: a window open for a day held 7 GB of them.
//!
//! So `img` is given a source of ours instead:
//!
//! - A **thumbnail** (`fit`) is kept at the size it is drawn, its full
//!   decode let go at once.
//! - All of them together stay within [`BUDGET`]. Beyond it, those not drawn
//!   for the longest go, and are read again if they are scrolled back to.
//!   What a window's last frame shows never does.

use gpui_kit::{
    App, Asset as _, AssetLogger, EntityId, Global, Image, ImageAssetLoader, ImageCacheError,
    ImageSource, Pixels, RenderImage, Resource, SharedUri, Size, Task, Window, WindowId,
};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

/// The most decoded pictures may hold (their textures hold as much again).
const BUDGET: usize = 192 * 1024 * 1024;
/// Over it, this much is kept: not one let go for every one that comes.
const KEEP: usize = BUDGET / 4 * 3;

type Loaded = Result<Arc<RenderImage>, ImageCacheError>;

#[derive(Clone, PartialEq, Eq, Hash)]
enum Origin {
    Resource(Resource),
    /// By its bytes ([`Image::id`]).
    Bytes(u64),
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct Key {
    from: Origin,
    /// The box it has to fill, in device pixels; `None` for all of it.
    fit: Option<(u32, u32)>,
}

enum State {
    /// The views to draw again when it is here.
    Loading(HashSet<EntityId>, #[allow(dead_code)] Task<()>),
    Here(Loaded),
}

struct Entry {
    state: State,
    bytes: usize,
    /// When it was last drawn ([`Pictures::clock`]).
    used: u64,
    /// And in which of a window's frames.
    drawn: HashMap<WindowId, u64>,
}

#[derive(Default)]
struct Pictures {
    entries: HashMap<Key, Entry>,
    bytes: usize,
    clock: u64,
    /// Frames each window has drawn pictures in.
    frames: HashMap<WindowId, u64>,
    /// Windows in the middle of one.
    drawing: HashSet<WindowId>,
}

impl Global for Pictures {}

/// The image file at `path` (in the browser none is within reach); as a thumbnail to fill `fit`, if given.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
pub fn file(path: &Path, fit: Option<Size<Pixels>>) -> ImageSource {
    resource(Resource::Path(path.into()), fit)
}

/// The image at a web address; as a thumbnail to fill `fit`, if given.
pub fn web(uri: &SharedUri, fit: Option<Size<Pixels>>) -> ImageSource {
    resource(Resource::Uri(uri.clone()), fit)
}

fn resource(from: Resource, fit: Option<Size<Pixels>>) -> ImageSource {
    source(Origin::Resource(from.clone()), fit, move |cx| {
        let load = AssetLogger::<ImageAssetLoader>::load(from.clone(), cx);
        cx.background_executor().spawn(load)
    })
}

/// An image in memory; as a thumbnail to fill `fit`, if given.
pub fn image(image: Arc<Image>, fit: Option<Size<Pixels>>) -> ImageSource {
    source(Origin::Bytes(image.id()), fit, move |cx| {
        let (image, svg) = (image.clone(), cx.svg_renderer());
        cx.background_executor().spawn(async move {
            image.to_image_data(svg).map_err(|err| {
                tracing::warn!(%err, "a picture couldn't be decoded");
                err.into()
            })
        })
    })
}

fn source(
    from: Origin,
    fit: Option<Size<Pixels>>,
    load: impl Fn(&mut App) -> Task<Loaded> + 'static,
) -> ImageSource {
    ImageSource::Custom(Arc::new(move |window, cx| {
        let scale = window.scale_factor();
        let pixels = |side: Pixels| (f32::from(side) * scale).ceil().max(1.) as u32;
        let key = Key {
            from: from.clone(),
            fit: fit.map(|fit| (pixels(fit.width), pixels(fit.height))),
        };
        draw(key, &load, window, cx)
    }))
}

/// The window is drawing a frame: what isn't in it has gone out of sight.
/// Said for every frame, or the pictures of one without any would count as
/// on screen for ever.
pub fn frame_drawn(window: &Window, cx: &mut App) {
    let id = window.window_handle().window_id();
    if cx.default_global::<Pictures>().drawing.insert(id) {
        // Runs once the frame is drawn.
        cx.defer(move |cx| {
            let pictures = cx.global_mut::<Pictures>();
            pictures.drawing.remove(&id);
            *pictures.frames.entry(id).or_default() += 1;
            trim(BUDGET, KEEP, cx);
        });
    }
}

/// The picture, if it is here; else it is loaded, and the view now being
/// drawn is drawn again when it is.
fn draw(
    key: Key,
    load: &dyn Fn(&mut App) -> Task<Loaded>,
    window: &mut Window,
    cx: &mut App,
) -> Option<Loaded> {
    frame_drawn(window, cx);
    let id = window.window_handle().window_id();
    if !cx.global::<Pictures>().entries.contains_key(&key) {
        let loading = load(cx);
        let task = cx.spawn({
            let key = key.clone();
            async move |cx| {
                let mut picture = loading.await;
                if let (Ok(full), Some(fit)) = (&picture, key.fit) {
                    let full = full.clone();
                    let small = cx
                        .background_executor()
                        .spawn(async move { shrunk(full, fit) });
                    picture = Ok(small.await);
                }
                cx.update(|cx| arrived(&key, picture, cx));
            }
        });
        cx.global_mut::<Pictures>().entries.insert(
            key.clone(),
            Entry {
                state: State::Loading(HashSet::new(), task),
                bytes: 0,
                used: 0,
                drawn: HashMap::new(),
            },
        );
    }
    let view = window.current_view();
    let pictures = cx.global_mut::<Pictures>();
    pictures.clock += 1;
    let frame = pictures.frames.get(&id).copied().unwrap_or(0);
    let entry = pictures.entries.get_mut(&key)?;
    entry.used = pictures.clock;
    entry.drawn.insert(id, frame);
    match &mut entry.state {
        State::Loading(views, _) => {
            views.insert(view);
            None
        }
        State::Here(picture) => Some(picture.clone()),
    }
}

fn arrived(key: &Key, picture: Loaded, cx: &mut App) {
    let bytes = picture.as_ref().map_or(0, |picture| size(picture));
    let pictures = cx.global_mut::<Pictures>();
    let Some(entry) = pictures.entries.get_mut(key) else {
        return;
    };
    entry.bytes = bytes;
    pictures.bytes += bytes;
    // (Its task is this one, ending: it may go.)
    if let State::Loading(views, _) = std::mem::replace(&mut entry.state, State::Here(picture)) {
        views.into_iter().for_each(|view| cx.notify(view));
    }
    trim(BUDGET, KEEP, cx);
}

fn size(picture: &RenderImage) -> usize {
    (0..picture.frame_count())
        .filter_map(|frame| picture.as_bytes(frame))
        .map(<[u8]>::len)
        .sum()
}

/// Over `budget`, let the longest unseen go until `keep` is left.
fn trim(budget: usize, keep: usize, cx: &mut App) {
    if cx.global::<Pictures>().bytes <= budget {
        return;
    }
    let open: HashSet<WindowId> = cx.windows().iter().map(|w| w.window_id()).collect();
    let pictures = cx.global_mut::<Pictures>();
    pictures.frames.retain(|id, _| open.contains(id));
    let frames = &pictures.frames;
    let mut unseen: Vec<(u64, Key)> = pictures
        .entries
        .iter()
        .filter(|(_, entry)| entry.bytes > 0)
        .filter(|(_, entry)| {
            !entry
                .drawn
                .iter()
                .any(|(id, frame)| frames.get(id).is_some_and(|now| frame + 1 >= *now))
        })
        .map(|(key, entry)| (entry.used, key.clone()))
        .collect();
    unseen.sort_by_key(|(used, _)| *used);
    let mut gone = Vec::new();
    for (_, key) in unseen {
        if pictures.bytes <= keep {
            break;
        }
        if let Some(entry) = pictures.entries.remove(&key) {
            pictures.bytes -= entry.bytes;
            if let State::Here(Ok(picture)) = entry.state {
                gone.push(picture);
            }
        }
    }
    if gone.is_empty() {
        return;
    }
    for picture in gone {
        cx.drop_image(picture, None);
    }
    // No frame drawn before this is shown again: one could still point at a
    // texture that is gone.
    cx.refresh_windows();
}

/// `full` made just large enough to cover `fit`. Only its first frame: what
/// moves does so where all of it is shown.
fn shrunk(full: Arc<RenderImage>, fit: (u32, u32)) -> Arc<RenderImage> {
    let size = full.size(0);
    let (w, h) = (size.width.0.max(0) as u32, size.height.0.max(0) as u32);
    let Some(bytes) = full.as_bytes(0).filter(|_| w > 0 && h > 0) else {
        return full;
    };
    let scale = (fit.0 as f32 / w as f32).max(fit.1 as f32 / h as f32);
    let Some(whole) = image::ImageBuffer::<image::Rgba<u8>, &[u8]>::from_raw(w, h, bytes) else {
        return full;
    };
    let side = |side: u32| ((side as f32 * scale).ceil() as u32).clamp(1, side);
    let small = if scale >= 0.8 {
        if full.frame_count() == 1 {
            return full;
        }
        image::RgbaImage::from_raw(w, h, bytes.to_vec())
    } else if bytes.as_chunks::<4>().0.iter().all(|p| p[3] == 255) {
        Some(image::imageops::thumbnail(&whole, side(w), side(h)))
    } else {
        // What can be seen through counts for as much as it is seen, or its
        // colour (often black) would show along the edges.
        let mut seen = image::RgbaImage::from_raw(w, h, bytes.to_vec());
        if let Some(seen) = &mut seen {
            for p in seen.pixels_mut() {
                let a = p.0[3] as u16;
                (0..3).for_each(|i| p.0[i] = (p.0[i] as u16 * a / 255) as u8);
            }
        }
        seen.map(|seen| {
            let mut small = image::imageops::thumbnail(&seen, side(w), side(h));
            for p in small.pixels_mut().filter(|p| p.0[3] > 0) {
                let a = p.0[3] as u16;
                (0..3).for_each(|i| p.0[i] = (p.0[i] as u16 * 255 / a).min(255) as u8);
            }
            small
        })
    };
    small.map_or(full, |small| {
        Arc::new(RenderImage::new(vec![image::Frame::new(small)]))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::{
        IntoElement, ParentElement as _, Render, Styled as _, TestAppContext, div, img,
    };

    fn picture(w: u32, h: u32, pixel: [u8; 4]) -> Arc<RenderImage> {
        let pixels = image::RgbaImage::from_pixel(w, h, image::Rgba(pixel));
        Arc::new(RenderImage::new(vec![image::Frame::new(pixels)]))
    }

    #[test]
    fn a_thumbnail_is_as_large_as_it_is_drawn() {
        let small = shrunk(picture(2560, 1440, [10, 20, 30, 255]), (240, 240));
        assert_eq!((small.size(0).width.0, small.size(0).height.0), (427, 240));
        assert_eq!(small.as_bytes(0).unwrap()[..4], [10, 20, 30, 255]);
        // Never larger than it is; see-through keeps its colour.
        let icon = picture(16, 16, [200, 100, 50, 128]);
        assert_eq!(shrunk(icon.clone(), (240, 240)).id, icon.id);
        let small = shrunk(picture(400, 400, [200, 100, 50, 128]), (40, 40));
        let p = &small.as_bytes(0).unwrap()[..4];
        assert!(p[0].abs_diff(200) < 3 && p[3] == 128, "{p:?}");
    }

    struct Shows(Vec<Arc<Image>>);

    impl Render for Shows {
        fn render(
            &mut self,
            window: &mut Window,
            cx: &mut gpui_kit::Context<Self>,
        ) -> impl IntoElement {
            frame_drawn(window, cx);
            div()
                .size_full()
                .children(self.0.iter().map(|i| img(image(i.clone(), None)).size_4()))
        }
    }

    #[gpui_kit::test]
    fn unseen_pictures_go_and_seen_ones_stay(cx: &mut TestAppContext) {
        let png = |shade: u8| {
            let mut bytes = std::io::Cursor::new(Vec::new());
            image::RgbaImage::from_pixel(64, 64, image::Rgba([shade, 0, 0, 255]))
                .write_to(&mut bytes, image::ImageFormat::Png)
                .unwrap();
            Arc::new(Image::from_bytes(
                gpui_kit::ImageFormat::Png,
                bytes.into_inner(),
            ))
        };
        let (a, b) = (png(1), png(2));
        let (view, cx) = cx.add_window_view(|_, _| Shows(vec![a.clone(), b.clone()]));
        cx.run_until_parked();
        let here = |cx: &mut gpui_kit::VisualTestContext, image: &Arc<Image>| {
            cx.update(|_, cx| {
                cx.global::<Pictures>().entries.iter().any(|(key, e)| {
                    key.from == Origin::Bytes(image.id()) && matches!(e.state, State::Here(Ok(_)))
                })
            })
        };
        assert!(here(cx, &a) && here(cx, &b));
        // Both are on screen: over the budget or not, they stay.
        cx.update(|_, cx| trim(0, 0, cx));
        assert!(here(cx, &a) && here(cx, &b));
        view.update(cx, |view, cx| {
            view.0.remove(0);
            cx.notify();
        });
        cx.run_until_parked();
        cx.update(|_, cx| trim(0, 0, cx));
        assert!(!here(cx, &a) && here(cx, &b));
        // Scrolled back to: it is read again.
        view.update(cx, |view, cx| {
            view.0.push(a.clone());
            cx.notify();
        });
        cx.run_until_parked();
        assert!(here(cx, &a) && here(cx, &b));
        // A frame with no pictures at all: none of them is on screen.
        view.update(cx, |view, cx| {
            view.0.clear();
            cx.notify();
        });
        cx.run_until_parked();
        cx.update(|_, cx| trim(0, 0, cx));
        assert!(!here(cx, &a) && !here(cx, &b));
    }
}

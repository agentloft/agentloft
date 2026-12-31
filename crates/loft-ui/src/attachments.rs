//! Composer attachments: from the clipboard (⌘V), dropped files or the
//! paperclip picker. Sent with the message; the daemon stores them. Images
//! reach the agent natively (Claude image blocks, Codex `localImage`); other
//! files (PDFs, documents, data) as paths it reads with its own tools.

use crate::press::ClaimsPress as _;
use crate::theme::Palette;
use gpui_kit::assets::IconName;
use gpui_kit::component::{Icon, Sizable as _, h_flex};
use gpui_kit::{
    AnyElement, ClipboardEntry, ClipboardItem, Image, ImageFormat, InteractiveElement as _,
    IntoElement, ObjectFit, ParentElement as _, SharedString, StatefulInteractiveElement as _,
    Styled as _, StyledImage as _, div, img, px,
};
use loft_protocol::Attachment;
use std::path::Path;
use std::sync::Arc;

/// Per-message limit (the daemon enforces the same).
pub const MAX_IMAGES: usize = 10;
const MAX_BYTES: usize = 20 * 1024 * 1024;

/// Result of reading dropped or picked files: attached items plus any
/// user-facing reasons files were skipped.
#[derive(Default)]
pub struct ReadAttachments {
    pub attached: Vec<PendingImage>,
    pub skipped: Vec<String>,
}

/// One toast message summarizing skipped files, if any.
pub fn skipped_message(skipped: &[String]) -> Option<String> {
    match skipped {
        [] => None,
        [one] => Some(one.clone()),
        [a, b] => Some(format!("{a} {b}")),
        [a, b, c] => Some(format!("{a} {b} {c}")),
        [a, b, rest @ ..] => Some(format!("{a} {b} (+{} more not attached)", rest.len())),
    }
}

/// An attachment waiting in the composer: an image (with its preview) or
/// any other file (either uploaded bytes or, on a local desktop session, a
/// path on disk).
#[derive(Clone)]
pub struct PendingImage {
    pub name: String,
    pub mime: &'static str,
    pub data: Arc<Vec<u8>>,
    /// A non-image file already on this machine: sent by path so large files
    /// (e.g. screen recordings) don't need to be read into memory or copied.
    pub local_path: Option<std::path::PathBuf>,
    /// `None` for a file that isn't an image.
    pub preview: Option<Arc<Image>>,
}

impl PendingImage {
    fn new(name: String, format: ImageFormat, data: Vec<u8>) -> Option<Self> {
        let mime = mime_for(format)?;
        if data.len() > MAX_BYTES {
            return None;
        }
        let data = Arc::new(data);
        Some(Self {
            name,
            mime,
            local_path: None,
            preview: Some(Arc::new(Image::from_bytes(format, data.to_vec()))),
            data,
        })
    }

    /// A file that isn't an image (a PDF, a document, data), uploaded as
    /// bytes: the agent gets its stored path.
    pub fn file(name: String, data: Vec<u8>) -> Option<Self> {
        if data.len() > MAX_BYTES {
            return None;
        }
        Some(Self {
            mime: file_mime(&name),
            name,
            data: Arc::new(data),
            local_path: None,
            preview: None,
        })
    }

    /// A local non-image file referenced by path (no size cap; never loaded
    /// into RAM).
    pub fn local_file(name: String, path: std::path::PathBuf) -> Self {
        Self {
            mime: file_mime(&name),
            name,
            data: Arc::new(Vec::new()),
            local_path: Some(path),
            preview: None,
        }
    }

    /// An image if it is one, else a file.
    #[cfg(target_arch = "wasm32")]
    fn any(name: String, data: Vec<u8>) -> Option<Self> {
        match format_for_path(Path::new(&name)) {
            Some(format) => Self::new(name, format, data),
            None => Self::file(name, data),
        }
    }

    /// An attachment the daemon stored (a queued message's), read back.
    pub fn stored(name: String, path: &Path, data: Vec<u8>) -> Option<Self> {
        match format_for_path(path) {
            Some(format) => Self::new(name, format, data),
            None => Self::file(name, data),
        }
    }

    /// A PNG made by the app (e.g. a page screenshot).
    pub fn png(name: &str, data: Vec<u8>) -> Option<Self> {
        Self::new(name.to_owned(), ImageFormat::Png, data)
    }

    /// Build a `PendingImage` from a MIME type or file name (e.g. browser file upload).
    #[cfg(target_arch = "wasm32")]
    pub fn from_mime(name: String, mime: &str, data: Vec<u8>) -> Option<Self> {
        let format = match mime.to_ascii_lowercase().as_str() {
            "image/png" => ImageFormat::Png,
            "image/jpeg" | "image/jpg" => ImageFormat::Jpeg,
            "image/gif" => ImageFormat::Gif,
            "image/webp" => ImageFormat::Webp,
            _ => return Self::any(name, data),
        };
        Self::new(name, format, data)
    }

    pub fn to_attachment(&self) -> Attachment {
        if let Some(path) = &self.local_path {
            return Attachment {
                name: self.name.clone(),
                mime: self.mime.to_owned(),
                data: Default::default(),
                path: Some(path.to_string_lossy().into_owned()),
            };
        }
        Attachment {
            name: self.name.clone(),
            mime: self.mime.to_owned(),
            data: self.data.to_vec().into(),
            path: None,
        }
    }
}

fn mime_for(format: ImageFormat) -> Option<&'static str> {
    Some(match format {
        ImageFormat::Png => "image/png",
        ImageFormat::Jpeg => "image/jpeg",
        ImageFormat::Gif => "image/gif",
        ImageFormat::Webp => "image/webp",
        _ => return None,
    })
}

/// The MIME type sent for a file that isn't an image.
fn file_mime(name: &str) -> &'static str {
    let ext = Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("pdf") => "application/pdf",
        Some("mp4" | "m4v") => "video/mp4",
        Some("mov") => "video/quicktime",
        Some("webm") => "video/webm",
        Some("mkv") => "video/x-matroska",
        Some("avi") => "video/x-msvideo",
        Some("mp3") => "audio/mpeg",
        Some("wav") => "audio/wav",
        Some("m4a") => "audio/mp4",
        Some("ogg" | "opus") => "audio/ogg",
        Some("flac") => "audio/flac",
        Some("txt" | "md" | "csv" | "tsv" | "log" | "json" | "xml" | "html" | "yaml" | "yml") => {
            "text/plain"
        }
        _ => "application/octet-stream",
    }
}

pub(crate) fn format_for_path(path: &Path) -> Option<ImageFormat> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    Some(match ext.as_str() {
        "png" => ImageFormat::Png,
        "jpg" | "jpeg" => ImageFormat::Jpeg,
        "gif" => ImageFormat::Gif,
        "webp" => ImageFormat::Webp,
        _ => return None,
    })
}

/// Read dropped or picked files: images (up to 20 MB), and any other file.
/// When `allow_local_paths` is true (a local desktop session), non-image files
/// are referenced by path so large videos/recordings attach without a size cap
/// or memory copy. Blocking; run off the UI thread.
pub fn read_paths(paths: &[std::path::PathBuf], allow_local_paths: bool) -> ReadAttachments {
    let mut out = ReadAttachments::default();
    for path in paths {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        let meta = match std::fs::metadata(path) {
            Ok(meta) => meta,
            Err(err) => {
                tracing::info!(?path, %err, "not attached: could not read metadata");
                out.skipped.push(format!("`{name}` could not be read."));
                continue;
            }
        };
        if !meta.is_file() {
            tracing::info!(?path, "not attached: not a regular file");
            if meta.is_dir() {
                out.skipped
                    .push(format!("`{name}` is a folder and can't be attached."));
            } else {
                out.skipped.push(format!("`{name}` can't be attached."));
            }
            continue;
        }
        if let Some(format) = format_for_path(path) {
            if meta.len() > MAX_BYTES as u64 {
                tracing::info!(?path, len = meta.len(), "not attached: larger than 20 MB");
                out.skipped.push(format!("`{name}` is larger than 20 MB."));
                continue;
            }
            let Ok(data) = std::fs::read(path) else {
                tracing::info!(?path, "not attached: could not read file");
                out.skipped.push(format!("`{name}` could not be read."));
                continue;
            };
            if let Some(img) = PendingImage::new(name.clone(), format, data) {
                out.attached.push(img);
            } else {
                out.skipped.push(format!("`{name}` is larger than 20 MB."));
            }
            continue;
        }
        if allow_local_paths {
            if let Err(err) = std::fs::File::open(path) {
                tracing::info!(?path, %err, "not attached: could not open file");
                out.skipped.push(format!("`{name}` could not be read."));
                continue;
            }
            out.attached
                .push(PendingImage::local_file(name, path.clone()));
            continue;
        }
        if meta.len() > MAX_BYTES as u64 {
            tracing::info!(?path, len = meta.len(), "not attached: larger than 20 MB");
            out.skipped.push(format!("`{name}` is larger than 20 MB."));
            continue;
        }
        let Ok(data) = std::fs::read(path) else {
            tracing::info!(?path, "not attached: could not read file");
            out.skipped.push(format!("`{name}` could not be read."));
            continue;
        };
        if let Some(file) = PendingImage::file(name.clone(), data) {
            out.attached.push(file);
        } else {
            out.skipped.push(format!("`{name}` is larger than 20 MB."));
        }
    }
    out
}

/// Images on the clipboard (screenshots, copied images), if any.
pub fn from_clipboard(item: &ClipboardItem) -> Vec<PendingImage> {
    item.entries()
        .iter()
        .filter_map(|entry| match entry {
            ClipboardEntry::Image(image) => {
                let format = image.format();
                let ext = match format {
                    ImageFormat::Jpeg => "jpg",
                    ImageFormat::Gif => "gif",
                    ImageFormat::Webp => "webp",
                    _ => "png",
                };
                PendingImage::new(format!("pasted.{ext}"), format, image.bytes().to_vec())
            }
            _ => None,
        })
        .collect()
}

/// Thumbnails above the composer text, each removable.
pub fn strip(
    images: &[PendingImage],
    p: &Palette,
    on_remove: impl Fn(usize, &mut gpui_kit::Window, &mut gpui_kit::App) + Clone + 'static,
) -> Option<AnyElement> {
    if images.is_empty() {
        return None;
    }
    let mut row = h_flex().gap_2().px_2().pt_1().flex_wrap();
    for (ix, image) in images.iter().enumerate() {
        use gpui_kit::component::menu::ContextMenuExt as _;
        let on_remove = on_remove.clone();
        let remove = div()
            .id(SharedString::from(format!("attachment-x-{ix}")))
            .absolute()
            .top(px(3.))
            .right(px(3.))
            .size(px(18.))
            .flex()
            .items_center()
            .justify_center()
            .rounded_full()
            .bg(gpui_kit::black().opacity(0.6))
            .text_color(gpui_kit::white())
            .cursor_pointer()
            .child(Icon::new(IconName::X).xsmall())
            .claims_press()
            .on_click(move |_, window, cx| {
                cx.stop_propagation();
                on_remove(ix, window, cx)
            });
        let tile = div()
            .id(SharedString::from(format!("attachment-{ix}")))
            .h(px(56.))
            .rounded(px(10.))
            .overflow_hidden()
            .border_1()
            .border_color(p.border)
            .tooltip({
                let name = image.name.clone();
                move |window, cx| {
                    gpui_kit::component::tooltip::Tooltip::new(name.clone()).build(window, cx)
                }
            });
        let Some(preview) = image.preview.clone() else {
            row = row.child(file_tile(tile, &image.name, p).child(remove));
            continue;
        };
        let pic = crate::image_preview::Pic::Loaded {
            image: preview.clone(),
            name: image.name.clone(),
        };
        let open_pic = pic.clone();
        row = row.child(
            tile.w(px(56.))
                .cursor_pointer()
                .on_click(move |_, window, cx| {
                    crate::image_preview::open(open_pic.clone(), window, cx)
                })
                .child(
                    img(crate::pictures::image(
                        preview,
                        Some(gpui_kit::size(px(56.), px(56.))),
                    ))
                    .size_full()
                    .object_fit(ObjectFit::Cover),
                )
                .child(remove)
                .context_menu(crate::image_preview::menu(pic)),
        );
    }
    Some(row.into_any_element())
}

/// A file that isn't an image, as a tile: its icon and name.
pub fn file_tile<E: gpui_kit::ParentElement + gpui_kit::Styled>(
    tile: E,
    name: &str,
    p: &Palette,
) -> E {
    let mime = file_mime(name);
    let icon = if mime == "application/pdf" {
        IconName::FileText
    } else if mime.starts_with("video/") {
        IconName::Film
    } else if mime.starts_with("audio/") {
        IconName::FileMusic
    } else {
        IconName::File
    };
    tile.flex()
        .items_center()
        .gap_2()
        .pl_3()
        .pr_6()
        .max_w(px(220.))
        .bg(p.elevated)
        .child(Icon::new(icon).small().text_color(p.muted_foreground))
        .child(
            div()
                .min_w_0()
                .text_sm()
                .text_color(p.foreground)
                .truncate()
                .child(SharedString::from(name.to_owned())),
        )
}

/// Browser / phone PWA file picker via `<input type="file" multiple>`.
#[cfg(target_arch = "wasm32")]
pub async fn pick_images_web() -> ReadAttachments {
    use std::cell::RefCell;
    use std::rc::Rc;
    use wasm_bindgen::JsCast as _;
    use wasm_bindgen::closure::Closure;

    let Some(doc) = web_sys::window().and_then(|w| w.document()) else {
        return ReadAttachments::default();
    };
    let Ok(el) = doc.create_element("input") else {
        return ReadAttachments::default();
    };
    let Ok(input) = el.dyn_into::<web_sys::HtmlInputElement>() else {
        return ReadAttachments::default();
    };
    input.set_type("file");
    input.set_multiple(true);

    let (tx, rx) = futures::channel::oneshot::channel::<Option<web_sys::FileList>>();
    let tx = Rc::new(RefCell::new(Some(tx)));

    let tx_change = tx.clone();
    let input_change = input.clone();
    let on_change = Closure::once(move |_ev: web_sys::Event| {
        if let Some(tx) = tx_change.borrow_mut().take() {
            let _ = tx.send(input_change.files());
        }
    });
    let tx_cancel = tx;
    let on_cancel = Closure::once(move |_ev: web_sys::Event| {
        if let Some(tx) = tx_cancel.borrow_mut().take() {
            let _ = tx.send(None);
        }
    });

    let _ = input.add_event_listener_with_callback("change", on_change.as_ref().unchecked_ref());
    let _ = input.add_event_listener_with_callback("cancel", on_cancel.as_ref().unchecked_ref());
    input.click();

    let files = rx.await.ok().flatten();
    let _ = input.remove_event_listener_with_callback("change", on_change.as_ref().unchecked_ref());
    let _ = input.remove_event_listener_with_callback("cancel", on_cancel.as_ref().unchecked_ref());
    drop(on_change);
    drop(on_cancel);

    let Some(files) = files else {
        return ReadAttachments::default();
    };
    let mut out = ReadAttachments::default();
    let total = files.length();
    let len = total.min(MAX_IMAGES as u32);
    for i in 0..len {
        let Some(file) = files.get(i) else {
            continue;
        };
        let name = file.name();
        if file.size() > MAX_BYTES as f64 {
            out.skipped.push(format!("`{name}` is larger than 20 MB."));
            continue;
        }
        let Ok(buf) = wasm_bindgen_futures::JsFuture::from(file.array_buffer()).await else {
            out.skipped.push(format!("`{name}` could not be read."));
            continue;
        };
        let bytes = js_sys::Uint8Array::new(&buf).to_vec();
        if let Some(img) = PendingImage::from_mime(name.clone(), &file.type_(), bytes) {
            out.attached.push(img);
        } else {
            out.skipped.push(format!("`{name}` is larger than 20 MB."));
        }
    }
    if total > MAX_IMAGES as u32 {
        out.skipped
            .push(format!("At most {MAX_IMAGES} attachments per message."));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn images_and_other_files_are_read_but_not_folders() {
        let dir = tempfile::tempdir().unwrap();
        let png = dir.path().join("shot.PNG");
        std::fs::write(&png, [0x89, b'P', b'N', b'G']).unwrap();
        let pdf = dir.path().join("Report.pdf");
        std::fs::write(&pdf, b"%PDF-1.7").unwrap();
        let txt = dir.path().join("notes.txt");
        std::fs::write(&txt, "hi").unwrap();
        let clip = dir.path().join("demo.mp4");
        std::fs::write(&clip, b"ftypmp42").unwrap();
        let folder = dir.path().join("folder");
        std::fs::create_dir(&folder).unwrap();

        let read = read_paths(&[png, pdf, txt, clip.clone(), folder], true);
        let got: Vec<_> = read
            .attached
            .iter()
            .map(|a| {
                (
                    a.name.as_str(),
                    a.mime,
                    a.preview.is_some(),
                    a.local_path.is_some(),
                )
            })
            .collect();
        assert_eq!(
            got,
            [
                ("shot.PNG", "image/png", true, false),
                ("Report.pdf", "application/pdf", false, true),
                ("notes.txt", "text/plain", false, true),
                ("demo.mp4", "video/mp4", false, true),
            ]
        );
        let att = read.attached[3].to_attachment();
        assert_eq!(att.path.as_deref(), Some(clip.to_string_lossy().as_ref()));
        assert!(att.data.0.is_empty());
        assert_eq!(read.skipped.len(), 1);
        assert!(read.skipped[0].contains("folder"));
    }

    #[test]
    fn large_video_attaches_by_path_locally_but_is_rejected_remotely() {
        let dir = tempfile::tempdir().unwrap();
        let mov = dir.path().join("Screen Recording.mov");
        let file = std::fs::File::create(&mov).unwrap();
        file.set_len((MAX_BYTES + 1024) as u64).unwrap();
        drop(file);

        let local = read_paths(std::slice::from_ref(&mov), true);
        assert_eq!(local.attached.len(), 1);
        assert!(local.skipped.is_empty());
        assert_eq!(local.attached[0].mime, "video/quicktime");
        assert_eq!(local.attached[0].local_path.as_deref(), Some(mov.as_path()));
        assert!(local.attached[0].data.is_empty());

        let remote = read_paths(std::slice::from_ref(&mov), false);
        assert!(remote.attached.is_empty());
        assert_eq!(remote.skipped.len(), 1);
        assert!(remote.skipped[0].contains("20 MB"));
    }

    #[test]
    fn skipped_message_summarizes_reasons() {
        assert_eq!(skipped_message(&[]), None);
        assert_eq!(skipped_message(&["a".into()]), Some("a".into()));
        assert_eq!(
            skipped_message(&["a".into(), "b".into(), "c".into(), "d".into()]),
            Some("a b (+2 more not attached)".into())
        );
    }
}

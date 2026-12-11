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

/// An attachment waiting in the composer: an image (with its preview) or
/// any other file.
#[derive(Clone)]
pub struct PendingImage {
    pub name: String,
    pub mime: &'static str,
    pub data: Arc<Vec<u8>>,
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
            preview: Some(Arc::new(Image::from_bytes(format, data.to_vec()))),
            data,
        })
    }

    /// A file that isn't an image (a PDF, a document, data): the agent gets
    /// its path.
    pub fn file(name: String, data: Vec<u8>) -> Option<Self> {
        if data.len() > MAX_BYTES {
            return None;
        }
        Some(Self {
            mime: file_mime(&name),
            name,
            data: Arc::new(data),
            preview: None,
        })
    }

    /// An image if it is one, else a file.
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
        Attachment {
            name: self.name.clone(),
            mime: self.mime.to_owned(),
            data: self.data.to_vec().into(),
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

/// Read dropped or picked files: images, and any other file (folders and
/// files over the size limit are skipped). Blocking; run off the UI thread.
pub fn read_paths(paths: &[std::path::PathBuf]) -> Vec<PendingImage> {
    paths
        .iter()
        .filter_map(|path| {
            let meta = std::fs::metadata(path).ok()?;
            if !meta.is_file() || meta.len() > MAX_BYTES as u64 {
                tracing::info!(?path, "not attached: a folder, or larger than 20 MB");
                return None;
            }
            let data = std::fs::read(path).ok()?;
            let name = path.file_name()?.to_string_lossy().into_owned();
            PendingImage::any(name, data)
        })
        .collect()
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
                .child(img(preview).size_full().object_fit(ObjectFit::Cover))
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
    let icon = if file_mime(name) == "application/pdf" {
        IconName::FileText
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

/// Browser / phone PWA image picker via `<input type="file" accept="image/*" multiple>`.
#[cfg(target_arch = "wasm32")]
pub async fn pick_images_web() -> Vec<PendingImage> {
    use std::cell::RefCell;
    use std::rc::Rc;
    use wasm_bindgen::JsCast as _;
    use wasm_bindgen::closure::Closure;

    let Some(doc) = web_sys::window().and_then(|w| w.document()) else {
        return Vec::new();
    };
    let Ok(el) = doc.create_element("input") else {
        return Vec::new();
    };
    let Ok(input) = el.dyn_into::<web_sys::HtmlInputElement>() else {
        return Vec::new();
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
        return Vec::new();
    };
    let mut out = Vec::new();
    let len = files.length().min(MAX_IMAGES as u32);
    for i in 0..len {
        let Some(file) = files.get(i) else {
            continue;
        };
        let Ok(buf) = wasm_bindgen_futures::JsFuture::from(file.array_buffer()).await else {
            continue;
        };
        let bytes = js_sys::Uint8Array::new(&buf).to_vec();
        if let Some(img) = PendingImage::from_mime(file.name(), &file.type_(), bytes) {
            out.push(img);
        }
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
        let folder = dir.path().join("folder");
        std::fs::create_dir(&folder).unwrap();
        let read = read_paths(&[png, pdf, txt, folder]);
        let got: Vec<_> = read
            .iter()
            .map(|a| (a.name.as_str(), a.mime, a.preview.is_some()))
            .collect();
        assert_eq!(
            got,
            [
                ("shot.PNG", "image/png", true),
                ("Report.pdf", "application/pdf", false),
                ("notes.txt", "text/plain", false),
            ]
        );
    }
}

//! The machine the daemon runs on, as the UI reaches it.
//!
//! The desktop app runs on that machine: it reads `config.toml`, themes and
//! its own state files directly, and draws images straight from their
//! paths. In the browser (ADR-0016) there is no such filesystem, so the same
//! calls go through the daemon instead:
//!
//! - the **settings files** are mirrored in memory from `Request::UiFiles`
//!   and re-asked for every few seconds; a write updates the mirror at once
//!   and is sent on (`ChangeSetting`, `SaveTheme`, `DeleteTheme`,
//!   `PutUiState`);
//! - **images** are fetched with `Request::ReadPath` (which only reaches
//!   into projects, thread folders and Agentloft's own attachments and
//!   icons) and kept in a small cache;
//! - the **window layout** is this browser's own, so it lives in the
//!   browser's `localStorage` rather than on the daemon's disk.
//!
//! Views call these functions and never ask which of the two they are on,
//! except to hide what the browser can't do ([`IS_WEB`]).

use gpui_kit::{Pixels, Size};
use loft_config::{Config, Paths, SettingValue};
use loft_protocol::ThreadId;
use std::path::{Path, PathBuf};

/// Running in a browser, against a daemon somewhere else.
pub const IS_WEB: bool = cfg!(target_arch = "wasm32");

/// "Not available in the browser", for panels the web client lacks.
pub const NOT_IN_BROWSER: &str = "Not available in the browser";

pub use imp::*;

/// `config.toml`, parsed.
pub fn load_config(paths: &Paths) -> anyhow::Result<Config> {
    match read_to_string(&paths.config_file()) {
        Ok(text) => Ok(toml::from_str(&text)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
        Err(e) => Err(e.into()),
    }
}

/// Something to draw the image at `path` with, right now: the image, or
/// (in the browser, until it has been fetched) nothing visible. `fit`: the
/// box it fills, for a thumbnail (see [`crate::pictures`]).
pub fn image_or_blank(
    path: &Path,
    thread: Option<&ThreadId>,
    fit: Option<Size<Pixels>>,
) -> gpui_kit::ImageSource {
    /// A 1×1 transparent GIF.
    const BLANK: &[u8] = &[
        0x47, 0x49, 0x46, 0x38, 0x39, 0x61, 0x01, 0x00, 0x01, 0x00, 0x80, 0x00, 0x00, 0x00, 0x00,
        0x00, 0xff, 0xff, 0xff, 0x21, 0xf9, 0x04, 0x01, 0x00, 0x00, 0x00, 0x00, 0x2c, 0x00, 0x00,
        0x00, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x02, 0x02, 0x44, 0x01, 0x00, 0x3b,
    ];
    thread_local! {
        static BLANK_IMAGE: std::sync::Arc<gpui_kit::Image> = std::sync::Arc::new(
            gpui_kit::Image::from_bytes(gpui_kit::ImageFormat::Gif, BLANK.to_vec()),
        );
    }
    image(path, thread, fit).unwrap_or_else(|| BLANK_IMAGE.with(|blank| blank.clone().into()))
}

/// Decode a JPEG into what GPUI paints (BGRA), off the main thread where
/// there is another one. `None` if it isn't a JPEG.
pub fn decode_jpeg(
    bytes: Vec<u8>,
    cx: &gpui_kit::App,
) -> gpui_kit::Task<Option<std::sync::Arc<gpui_kit::RenderImage>>> {
    cx.background_executor().spawn(async move {
        let mut pixels = image::load_from_memory_with_format(&bytes, image::ImageFormat::Jpeg)
            .ok()?
            .into_rgba8();
        for pixel in pixels.as_chunks_mut::<4>().0 {
            pixel.swap(0, 2);
        }
        Some(std::sync::Arc::new(gpui_kit::RenderImage::new(vec![
            image::Frame::new(pixels),
        ])))
    })
}

/// Largest image fetched across the wire from a daemon (in chunks when it
/// exceeds one `ReadPath` reply).
const MAX_IMAGE_FETCH: u64 = 25 * 1024 * 1024;

/// Width ÷ height of an image from its bytes.
fn blob_ratio(bytes: &[u8]) -> Option<f32> {
    let size = imagesize::blob_size(bytes).ok()?;
    (size.width > 0 && size.height > 0).then(|| size.width as f32 / size.height as f32)
}

/// An image's format from its first bytes, else from its file name.
pub fn image_format(path: &Path, bytes: &[u8]) -> Option<gpui_kit::ImageFormat> {
    use gpui_kit::ImageFormat as F;
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    Some(match bytes {
        [0x89, b'P', b'N', b'G', ..] => F::Png,
        [0xff, 0xd8, 0xff, ..] => F::Jpeg,
        [b'G', b'I', b'F', b'8', ..] => F::Gif,
        [
            b'R',
            b'I',
            b'F',
            b'F',
            _,
            _,
            _,
            _,
            b'W',
            b'E',
            b'B',
            b'P',
            ..,
        ] => F::Webp,
        [b'B', b'M', ..] => F::Bmp,
        [0, 0, 1, 0, ..] => F::Ico,
        _ => match ext.as_deref() {
            Some("svg") => F::Svg,
            Some("png") => F::Png,
            Some("jpg" | "jpeg") => F::Jpeg,
            Some("gif") => F::Gif,
            Some("webp") => F::Webp,
            Some("bmp") => F::Bmp,
            Some("ico") => F::Ico,
            Some("tif" | "tiff") => F::Tiff,
            _ if bytes
                .iter()
                .take(256)
                .skip_while(|b| b.is_ascii_whitespace())
                .take(5)
                .eq(b"<svg ".iter())
                || bytes.starts_with(b"<?xml") =>
            {
                F::Svg
            }
            _ => return None,
        },
    })
}

#[cfg(not(target_arch = "wasm32"))]
mod imp {
    use super::*;
    use loft_client::{Client, ClientEvent};
    use tokio::sync::mpsc::UnboundedReceiver;

    /// Where connection I/O runs: a small tokio runtime (ADR-0010).
    pub type Runtime = tokio::runtime::Handle;

    /// The user's home folder.
    pub fn user_home() -> PathBuf {
        std::env::home_dir().unwrap_or_else(|| "/".into())
    }

    /// Whether shortcuts use ⌘ and Apple's key symbols.
    pub fn is_mac() -> bool {
        cfg!(target_os = "macos")
    }

    pub fn read(path: &Path) -> std::io::Result<Vec<u8>> {
        std::fs::read(path)
    }

    pub fn read_to_string(path: &Path) -> std::io::Result<String> {
        std::fs::read_to_string(path)
    }

    /// Write a settings or state file, creating its folder.
    pub fn write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(path, bytes)
    }

    pub fn remove_file(path: &Path) -> std::io::Result<()> {
        std::fs::remove_file(path)
    }

    pub fn exists(path: &Path) -> bool {
        path.exists()
    }

    /// The files in `dir` (not its folders).
    pub fn list_files(dir: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_file())
            .collect()
    }

    /// Changes when the file does.
    pub fn modified(path: &Path) -> Option<std::time::SystemTime> {
        std::fs::metadata(path).and_then(|m| m.modified()).ok()
    }

    /// Set one key in `config.toml`.
    pub fn write_setting(paths: &Paths, key: &[&str], value: SettingValue) -> anyhow::Result<()> {
        loft_config::write_setting(paths, key, value)
    }

    /// Connect to the daemon, starting it if it isn't running: this
    /// computer's, or the one on `remote` (an SSH host).
    pub async fn connect(
        runtime: Runtime,
        paths: Paths,
        remote: Option<String>,
        build: &'static str,
    ) -> anyhow::Result<(Client, UnboundedReceiver<ClientEvent>)> {
        runtime
            .spawn(async move {
                if let Some(host) = remote {
                    // No sound: that computer's browser plays it there.
                    return loft_client::ssh::connect_ssh(
                        &host,
                        loft_protocol::ClientKind::RemoteUi,
                        build,
                        &[],
                    )
                    .await;
                }
                loft_client::connect_or_spawn(
                    &paths,
                    &loft_client::daemon_binary(),
                    loft_protocol::ClientKind::LocalUi,
                    build,
                    &[loft_protocol::SOUND],
                )
                .await
            })
            .await
            .map_err(|e| anyhow::anyhow!(e))?
    }

    /// The store's connection came up or went away (the browser build
    /// routes its own requests through it).
    pub fn set_client(_client: Option<Client>) {}

    /// Something to draw the image at `path` with. GPUI loads this
    /// computer's files itself; one in a thread on another computer (a
    /// window on an SSH host) is fetched from its daemon, and isn't ready
    /// until it has come. (`thread`: whose image it is, and whose folder a
    /// relative path is in.)
    pub fn image(
        path: &Path,
        thread: Option<&ThreadId>,
        fit: Option<Size<Pixels>>,
    ) -> Option<gpui_kit::ImageSource> {
        if let Some(thread) = thread
            && let Some(client) = elsewhere::client_of_thread(thread)
        {
            let key = format!("{}\u{0}{}", thread.as_str(), path.display());
            let (path, thread) = (path.to_path_buf(), thread.clone());
            return elsewhere::picture(key, path.clone(), client, move |offset| {
                loft_protocol::Request::ReadPath {
                    path: path.to_string_lossy().into_owned(),
                    thread_id: Some(thread.clone()),
                    offset,
                }
            })
            .map(|image| crate::pictures::image(image, fit));
        }
        Some(crate::pictures::file(path, fit))
    }

    /// Width ÷ height of the image at `path`: read from disk for a local
    /// thread, or from the cached bytes once fetched for a remote one.
    pub fn image_ratio(path: &Path, thread: Option<&ThreadId>) -> Option<f32> {
        if let Some(thread) = thread
            && elsewhere::client_of_thread(thread).is_some()
        {
            let key = format!("{}\u{0}{}", thread.as_str(), path.display());
            return elsewhere::ratio(&key);
        }
        crate::items::image_ratio(path)
    }

    /// Something to draw a project's icon with, if it has one.
    pub fn project_icon(
        project: &loft_protocol::Project,
        fit: Size<Pixels>,
    ) -> Option<gpui_kit::ImageSource> {
        if let Some(client) = elsewhere::client_of_project(&project.id) {
            let key = format!(
                "project-icon\u{0}{}\u{0}{}",
                project.id.as_str(),
                project.icon.as_deref().unwrap_or("")
            );
            let id = project.id.clone();
            return elsewhere::picture(key, PathBuf::new(), client, move |_| {
                loft_protocol::Request::ProjectIcon {
                    project_id: id.clone(),
                }
            })
            .map(|image| crate::pictures::image(image, Some(fit)));
        }
        crate::project_icon::image(project).map(|path| crate::pictures::file(&path, Some(fit)))
    }

    /// Icons may have changed: look again.
    pub fn forget_project_icons() {
        crate::project_icon::forget();
        elsewhere::forget_project_icons();
    }

    /// Whether `thread` is on another computer (a window on an SSH host):
    /// its files aren't this computer's to look at.
    pub fn thread_is_elsewhere(thread: &ThreadId) -> bool {
        elsewhere::client_of_thread(thread).is_some()
    }

    /// Remember the app (to redraw when an image from another computer
    /// arrives). Call once at startup.
    pub fn init(cx: &mut gpui_kit::App) {
        elsewhere::init(cx);
    }

    /// `host`'s daemon is reached with `client` now (`None`: not now).
    pub fn set_remote_client(host: &str, client: Option<Client>) {
        elsewhere::set_client(host, client);
    }

    /// These threads and projects are on SSH host `host`: their images
    /// come from its daemon.
    pub fn note_remote(
        host: &str,
        threads: impl IntoIterator<Item = ThreadId>,
        projects: impl IntoIterator<Item = loft_protocol::ProjectId>,
    ) {
        elsewhere::note(host, threads, projects);
    }

    /// Images from other computers' daemons (windows on SSH hosts), by
    /// whose they are.
    mod elsewhere {
        use super::*;
        use loft_protocol::{ProjectId, Request, Response};
        use std::cell::RefCell;
        use std::collections::HashMap;
        use std::sync::Arc;

        /// Images kept at once, in bytes, before the cache starts over.
        const MAX_IMAGE_BYTES: usize = 96 * 1024 * 1024;

        enum Picture {
            Loading,
            Ready(Arc<gpui_kit::Image>, usize, Option<f32>),
            Missing,
        }

        #[derive(Default)]
        struct Elsewhere {
            app: Option<gpui_kit::AsyncApp>,
            clients: HashMap<String, Client>,
            threads: HashMap<ThreadId, String>,
            projects: HashMap<ProjectId, String>,
            images: HashMap<String, Picture>,
            image_bytes: usize,
            generation: u64,
        }

        thread_local! {
            static ELSEWHERE: RefCell<Elsewhere> = RefCell::new(Elsewhere::default());
        }

        fn with<T>(f: impl FnOnce(&mut Elsewhere) -> T) -> T {
            ELSEWHERE.with(|e| f(&mut e.borrow_mut()))
        }

        pub fn init(cx: &mut gpui_kit::App) {
            let app = cx.to_async();
            with(|e| e.app = Some(app));
        }

        pub fn set_client(host: &str, client: Option<Client>) {
            with(|e| {
                e.generation = e.generation.wrapping_add(1);
                // Drop failed or in-flight fetches so a disconnect race never
                // pins a picture to `Missing` across reconnect.
                e.images.retain(|_, p| matches!(p, Picture::Ready(..)));
                match client {
                    Some(client) => {
                        e.clients.insert(host.to_owned(), client);
                    }
                    None => {
                        e.clients.remove(host);
                    }
                }
            });
        }

        pub fn note(
            host: &str,
            threads: impl IntoIterator<Item = ThreadId>,
            projects: impl IntoIterator<Item = ProjectId>,
        ) {
            with(|e| {
                for thread in threads {
                    e.threads.insert(thread, host.to_owned());
                }
                for project in projects {
                    e.projects.insert(project, host.to_owned());
                }
            });
        }

        /// `Some` for a thread on another computer: its daemon's
        /// connection, if it is connected.
        pub fn client_of_thread(thread: &ThreadId) -> Option<Option<Client>> {
            with(|e| {
                let host = e.threads.get(thread)?;
                Some(e.clients.get(host).cloned())
            })
        }

        pub fn client_of_project(project: &ProjectId) -> Option<Option<Client>> {
            with(|e| {
                let host = e.projects.get(project)?;
                Some(e.clients.get(host).cloned())
            })
        }

        pub fn forget_project_icons() {
            with(|e| {
                let mut freed = 0;
                e.images.retain(|key, picture| {
                    if !key.starts_with("project-icon\u{0}") {
                        return true;
                    }
                    if let Picture::Ready(_, len, _) = picture {
                        freed += *len;
                    }
                    false
                });
                e.image_bytes = e.image_bytes.saturating_sub(freed);
            });
        }

        pub fn ratio(key: &str) -> Option<f32> {
            with(|e| match e.images.get(key) {
                Some(Picture::Ready(_, _, ratio)) => *ratio,
                _ => None,
            })
        }

        /// The picture cached under `key`; if there is none yet, `request`
        /// is sent for it and the windows redraw when it arrives.
        pub fn picture(
            key: String,
            name: PathBuf,
            client: Option<Client>,
            request: impl Fn(u64) -> Request + 'static,
        ) -> Option<Arc<gpui_kit::Image>> {
            let cached = with(|e| match e.images.get(&key) {
                Some(Picture::Ready(image, _, _)) => Some(Some(image.clone())),
                Some(Picture::Loading | Picture::Missing) => Some(None),
                None => None,
            });
            if let Some(found) = cached {
                return found;
            }
            let (Some(client), Some(app)) = (client, with(|e| e.app.clone())) else {
                return None;
            };
            let generation = with(|e| {
                e.images.insert(key.clone(), Picture::Loading);
                e.generation
            });
            app.spawn(async move |cx| {
                let picture = match client.request(request(0)).await {
                    Ok(Response::File { mut file }) => {
                        while file.truncated && file.size <= MAX_IMAGE_FETCH {
                            let next = file.bytes.0.len() as u64;
                            match client.request(request(next)).await {
                                Ok(Response::File { file: more })
                                    if more.offset == next && !more.bytes.0.is_empty() =>
                                {
                                    file.bytes.0.extend(more.bytes.0);
                                    file.truncated = more.truncated;
                                }
                                _ => break,
                            }
                        }
                        if file.truncated {
                            tracing::warn!(path = %name.display(), size = file.size, "remote image exceeded fetch limit");
                            Picture::Missing
                        } else {
                            let name = if name.as_os_str().is_empty() {
                                PathBuf::from(&file.abs_path)
                            } else {
                                name
                            };
                            match image_format(&name, &file.bytes.0) {
                                Some(format) => {
                                    let len = file.bytes.0.len();
                                    let ratio = blob_ratio(&file.bytes.0);
                                    Picture::Ready(
                                        Arc::new(gpui_kit::Image::from_bytes(format, file.bytes.0)),
                                        len,
                                        ratio,
                                    )
                                }
                                None => Picture::Missing,
                            }
                        }
                    }
                    Err(err) => {
                        tracing::warn!(%err, path = %name.display(), "remote image fetch failed");
                        Picture::Missing
                    }
                    Ok(_) => Picture::Missing,
                };
                let updated = with(|e| {
                    if !matches!(picture, Picture::Ready(..)) && e.generation != generation {
                        return false;
                    }
                    if let Picture::Ready(_, len, _) = &picture {
                        if e.image_bytes + len > MAX_IMAGE_BYTES {
                            e.images.retain(|_, p| !matches!(p, Picture::Ready(..)));
                            e.image_bytes = 0;
                        }
                        e.image_bytes += len;
                    }
                    e.images.insert(key, picture);
                    true
                });
                if updated {
                    cx.update(|cx| cx.refresh_windows());
                }
            })
            .detach();
            None
        }
    }

    /// The window layout to restore (`ui-session.json`).
    pub fn load_session(paths: &Paths) -> Option<Vec<u8>> {
        std::fs::read(paths.home.join("ui-session.json")).ok()
    }

    pub fn save_session(paths: &Paths, json: &[u8]) {
        let _ = std::fs::write(paths.home.join("ui-session.json"), json);
    }

    /// Signing out is the browser build's (there is no session here).
    pub fn sign_out() {}
}

#[cfg(target_arch = "wasm32")]
mod imp {
    use super::*;
    use loft_client::{Client, ClientEvent};
    use loft_protocol::{Request, Response, UiFiles};
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::time::{Duration, SystemTime};
    use tokio::sync::mpsc::UnboundedReceiver;

    /// Nothing to run I/O on: the browser's event loop does it. (`Clone`
    /// but not `Copy`, like the handle it stands in for.)
    #[derive(Debug, Clone, Default)]
    pub struct Runtime;

    /// Images kept at once, in bytes, before the cache starts over.
    const MAX_IMAGE_BYTES: usize = 96 * 1024 * 1024;
    /// How often the daemon is asked whether the settings files changed.
    const POLL: Duration = Duration::from_secs(3);
    const SESSION_KEY: &str = "agentloft.session";

    enum Picture {
        Loading,
        Ready(Arc<gpui_kit::Image>, usize, Option<f32>),
        Missing,
    }

    #[derive(Default)]
    struct Host {
        /// Agentloft's home and the user's home on the daemon's machine.
        home: PathBuf,
        user_home: PathBuf,
        /// The settings files, by path there. The counter stands in for a
        /// modification time: it goes up whenever the text changes.
        files: HashMap<PathBuf, (Vec<u8>, u64)>,
        revision: u64,
        /// The stamp of the last `UiFiles` answer.
        stamp: Option<String>,
        client: Option<Client>,
        app: Option<gpui_kit::AsyncApp>,
        images: HashMap<String, Picture>,
        image_bytes: usize,
        generation: u64,
    }

    thread_local! {
        static HOST: RefCell<Host> = RefCell::new(Host::default());
    }

    /// The browser is on an Apple device (set at start-up).
    static APPLE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    /// Whether shortcuts use ⌘ and Apple's key symbols: decided by the
    /// device the browser runs on, not the one the daemon does.
    pub fn is_mac() -> bool {
        APPLE.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn with<T>(f: impl FnOnce(&mut Host) -> T) -> T {
        HOST.with(|h| f(&mut h.borrow_mut()))
    }

    fn unsupported() -> std::io::Error {
        std::io::Error::new(std::io::ErrorKind::Unsupported, NOT_IN_BROWSER)
    }

    fn not_found() -> std::io::Error {
        std::io::Error::new(std::io::ErrorKind::NotFound, "no such file")
    }

    /// Remember the app (to redraw when an image arrives). Call once at
    /// startup.
    pub fn init(cx: &mut gpui_kit::App) {
        let apple = matches!(
            cx.platform_info().os,
            gpui_kit::OperatingSystem::Mac | gpui_kit::OperatingSystem::Ios
        );
        APPLE.store(apple, std::sync::atomic::Ordering::Relaxed);
        let app = cx.to_async();
        with(|h| h.app = Some(app));
    }

    /// Every thread is on the daemon's computer, not the browser's.
    pub fn thread_is_elsewhere(_thread: &ThreadId) -> bool {
        true
    }

    /// Take the daemon's copy of the settings files as the truth.
    pub fn install(files: UiFiles) -> Paths {
        with(|h| {
            h.home = PathBuf::from(&files.home);
            h.user_home = PathBuf::from(&files.user_home);
            let paths = Paths::new(&h.home);
            let mut fresh: HashMap<PathBuf, Vec<u8>> = HashMap::new();
            if !files.config_toml.is_empty() {
                fresh.insert(paths.config_file(), files.config_toml.into_bytes());
            }
            for theme in files.themes {
                fresh.insert(
                    paths.themes_dir().join(format!("{}.toml", theme.name)),
                    theme.text.into_bytes(),
                );
            }
            if let Some(sidebar) = files.sidebar {
                fresh.insert(h.home.join("ui-sidebar.json"), sidebar.into_bytes());
            }
            // Keep the counter of what didn't change, so only real changes
            // look modified.
            let mut next = HashMap::new();
            for (path, bytes) in fresh {
                let revision = match h.files.get(&path) {
                    Some((old, revision)) if *old == bytes => *revision,
                    _ => {
                        h.revision += 1;
                        h.revision
                    }
                };
                next.insert(path, (bytes, revision));
            }
            if next.len() != h.files.len() {
                h.revision += 1;
            }
            h.files = next;
            h.stamp = Some(files.stamp);
            paths
        })
    }

    /// The daemon's paths, once [`install`] has run.
    pub fn paths() -> Paths {
        with(|h| Paths::new(&h.home))
    }

    pub fn user_home() -> PathBuf {
        with(|h| h.user_home.clone())
    }

    pub fn read(path: &Path) -> std::io::Result<Vec<u8>> {
        with(|h| h.files.get(path).map(|(bytes, _)| bytes.clone())).ok_or_else(not_found)
    }

    pub fn read_to_string(path: &Path) -> std::io::Result<String> {
        String::from_utf8(read(path)?)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
    }

    pub fn exists(path: &Path) -> bool {
        with(|h| h.files.contains_key(path))
    }

    pub fn list_files(dir: &Path) -> Vec<PathBuf> {
        with(|h| {
            h.files
                .keys()
                .filter(|p| p.parent() == Some(dir))
                .cloned()
                .collect()
        })
    }

    pub fn modified(path: &Path) -> Option<SystemTime> {
        with(|h| h.files.get(path).map(|(_, revision)| *revision))
            .map(|revision| SystemTime::UNIX_EPOCH + Duration::from_secs(revision))
    }

    fn put(path: &Path, bytes: Vec<u8>) {
        with(|h| {
            h.revision += 1;
            let revision = h.revision;
            h.files.insert(path.to_path_buf(), (bytes, revision));
        });
    }

    /// Send a request for its effect; a refusal is logged (the next poll
    /// puts the mirror right).
    fn send(request: Request) {
        let Some(client) = with(|h| h.client.clone()) else {
            tracing::warn!("not connected; a settings change wasn't saved");
            return;
        };
        let pending = client.request(request);
        let Some(app) = with(|h| h.app.clone()) else {
            return;
        };
        app.spawn(async move |_| {
            if let Err(err) = pending.await {
                tracing::warn!(%err, "the daemon refused a settings change");
                // Ask again now rather than at the next poll.
                with(|h| h.stamp = None);
            }
        })
        .detach();
    }

    /// The custom theme a path under `<home>/themes` names.
    fn theme_id(path: &Path) -> Option<String> {
        let themes = with(|h| Paths::new(&h.home).themes_dir());
        (path.parent() == Some(themes.as_path()) && path.extension().is_some_and(|x| x == "toml"))
            .then(|| path.file_stem().map(|s| s.to_string_lossy().into_owned()))
            .flatten()
            .map(|stem| format!("custom:{stem}"))
    }

    pub fn write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
        let text = std::str::from_utf8(bytes)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?
            .to_owned();
        let sidebar = with(|h| h.home.join("ui-sidebar.json"));
        if let Some(id) = theme_id(path) {
            send(Request::SaveTheme {
                toml: text,
                select: false,
                id: Some(id),
            });
        } else if path == sidebar {
            send(Request::PutUiState {
                name: "sidebar".into(),
                json: text,
            });
        } else {
            return Err(unsupported());
        }
        put(path, bytes.to_vec());
        Ok(())
    }

    pub fn remove_file(path: &Path) -> std::io::Result<()> {
        let id = theme_id(path).ok_or_else(unsupported)?;
        send(Request::DeleteTheme { id });
        with(|h| {
            h.revision += 1;
            h.files.remove(path);
        });
        Ok(())
    }

    pub fn write_setting(paths: &Paths, key: &[&str], value: SettingValue) -> anyhow::Result<()> {
        let file = paths.config_file();
        let text = read_to_string(&file).unwrap_or_default();
        let json = match &value {
            SettingValue::Str(s) => serde_json::json!(s),
            SettingValue::Float(f) => serde_json::json!(f),
            SettingValue::Int(n) => serde_json::json!(n),
            SettingValue::Bool(b) => serde_json::json!(b),
            SettingValue::List(items) => serde_json::json!(items),
            SettingValue::Map(pairs) => serde_json::Value::Object(
                pairs
                    .iter()
                    .map(|(k, v)| (k.clone(), serde_json::json!(v)))
                    .collect(),
            ),
            SettingValue::Unset => serde_json::Value::Null,
        };
        let edited = loft_config::edit_setting(&text, key, value)?;
        put(&file, edited.into_bytes());
        send(Request::ChangeSetting {
            key: key.join("."),
            value: json,
            from: None,
        });
        Ok(())
    }

    pub async fn connect(
        _runtime: Runtime,
        _paths: Paths,
        _remote: Option<String>,
        build: &'static str,
    ) -> anyhow::Result<(Client, UnboundedReceiver<ClientEvent>)> {
        loft_client::web::connect(loft_protocol::ClientKind::RemoteUi, build).await
    }

    /// Ask the daemon for the settings files (all of them the first time,
    /// then only when they changed).
    pub async fn fetch_ui_files(client: &Client) -> anyhow::Result<bool> {
        let known = with(|h| h.stamp.clone());
        match client.request(Request::UiFiles { known }).await {
            Ok(Response::UiFiles { files: Some(files) }) => {
                install(*files);
                Ok(true)
            }
            Ok(_) => Ok(false),
            Err(err) => Err(anyhow::anyhow!(err)),
        }
    }

    pub fn set_client(client: Option<Client>) {
        let connected = client.is_some();
        let already = with(|h| {
            h.generation = h.generation.wrapping_add(1);
            // Drop failed or in-flight fetches so a disconnect race never pins
            // a picture to `Missing` or `Loading` across reconnect.
            h.images.retain(|_, p| matches!(p, Picture::Ready(..)));
            std::mem::replace(&mut h.client, client).is_some()
        });
        if !connected || already {
            return;
        }
        // Keep the mirror fresh for as long as this connection lasts.
        let Some(app) = with(|h| h.app.clone()) else {
            return;
        };
        app.spawn(async move |cx| {
            loop {
                cx.background_executor().timer(POLL).await;
                let Some(client) = with(|h| h.client.clone()) else {
                    break;
                };
                let _ = fetch_ui_files(&client).await;
            }
        })
        .detach();
    }

    fn image_key(path: &Path, thread: Option<&ThreadId>) -> String {
        match thread {
            Some(thread) => format!("{}\u{0}{}", thread.as_str(), path.display()),
            None => path.to_string_lossy().into_owned(),
        }
    }

    /// The picture cached under `key`; if there is none yet, `request` is
    /// sent for it and the windows redraw when it arrives. `name` helps
    /// tell its format.
    fn picture(
        key: String,
        name: PathBuf,
        request: impl Fn(u64) -> Request + 'static,
    ) -> Option<Arc<gpui_kit::Image>> {
        let cached = with(|h| match h.images.get(&key) {
            Some(Picture::Ready(image, _, _)) => Some(Some(image.clone())),
            Some(Picture::Loading | Picture::Missing) => Some(None),
            None => None,
        });
        if let Some(found) = cached {
            return found;
        }
        let (Some(client), Some(app)) = with(|h| (h.client.clone(), h.app.clone())) else {
            return None;
        };
        let generation = with(|h| {
            h.images.insert(key.clone(), Picture::Loading);
            h.generation
        });
        app.spawn(async move |cx| {
            let picture = match client.request(request(0)).await {
                Ok(Response::File { mut file }) => {
                    while file.truncated && file.size <= MAX_IMAGE_FETCH {
                        let next = file.bytes.0.len() as u64;
                        match client.request(request(next)).await {
                            Ok(Response::File { file: more })
                                if more.offset == next && !more.bytes.0.is_empty() =>
                            {
                                file.bytes.0.extend(more.bytes.0);
                                file.truncated = more.truncated;
                            }
                            _ => break,
                        }
                    }
                    if file.truncated {
                        tracing::warn!(path = %name.display(), size = file.size, "remote image exceeded fetch limit");
                        Picture::Missing
                    } else {
                        // The daemon says where it found it (a project's icon).
                        let name = if name.as_os_str().is_empty() {
                            PathBuf::from(&file.abs_path)
                        } else {
                            name
                        };
                        match image_format(&name, &file.bytes.0) {
                            Some(format) => {
                                let len = file.bytes.0.len();
                                let ratio = blob_ratio(&file.bytes.0);
                                Picture::Ready(
                                    Arc::new(gpui_kit::Image::from_bytes(format, file.bytes.0)),
                                    len,
                                    ratio,
                                )
                            }
                            None => Picture::Missing,
                        }
                    }
                }
                Err(err) => {
                    tracing::warn!(%err, path = %name.display(), "remote image fetch failed");
                    Picture::Missing
                }
                Ok(_) => Picture::Missing,
            };
            let updated = with(|h| {
                if !matches!(picture, Picture::Ready(..)) && h.generation != generation {
                    return false;
                }
                if let Picture::Ready(_, len, _) = &picture {
                    if h.image_bytes + len > MAX_IMAGE_BYTES {
                        h.images.retain(|_, p| !matches!(p, Picture::Ready(..)));
                        h.image_bytes = 0;
                    }
                    h.image_bytes += len;
                }
                h.images.insert(key, picture);
                true
            });
            if updated {
                cx.update(|cx| cx.refresh_windows());
            }
        })
        .detach();
        None
    }

    pub fn image(
        path: &Path,
        thread: Option<&ThreadId>,
        fit: Option<Size<Pixels>>,
    ) -> Option<gpui_kit::ImageSource> {
        let key = image_key(path, thread);
        let path_str = path.to_string_lossy().into_owned();
        let thread = thread.cloned();
        picture(key, path.to_path_buf(), move |offset| Request::ReadPath {
            path: path_str.clone(),
            thread_id: thread.clone(),
            offset,
        })
        .map(|image| crate::pictures::image(image, fit))
    }

    /// Width ÷ height of a cached image fetched from the daemon.
    pub fn image_ratio(path: &Path, thread: Option<&ThreadId>) -> Option<f32> {
        let key = image_key(path, thread);
        with(|h| match h.images.get(&key) {
            Some(Picture::Ready(_, _, ratio)) => *ratio,
            _ => None,
        })
    }

    const PROJECT_ICON: &str = "project-icon\u{0}";

    /// A project's icon, found and read by the daemon.
    pub fn project_icon(
        project: &loft_protocol::Project,
        fit: Size<Pixels>,
    ) -> Option<gpui_kit::ImageSource> {
        let key = format!(
            "{PROJECT_ICON}{}\u{0}{}",
            project.id.as_str(),
            project.icon.as_deref().unwrap_or("")
        );
        let id = project.id.clone();
        picture(key, PathBuf::new(), move |_| Request::ProjectIcon {
            project_id: id.clone(),
        })
        .map(|image| crate::pictures::image(image, Some(fit)))
    }

    pub fn forget_project_icons() {
        with(|h| {
            let mut freed = 0;
            h.images.retain(|key, picture| {
                if !key.starts_with(PROJECT_ICON) {
                    return true;
                }
                if let Picture::Ready(_, len, _) = picture {
                    freed += *len;
                }
                false
            });
            h.image_bytes = h.image_bytes.saturating_sub(freed);
        });
    }

    /// End this browser's session: the page signs out and goes back to
    /// pairing (the HTTP side of the session is the page's business).
    pub fn sign_out() {
        if let Some(window) = web_sys::window()
            && let Ok(event) = web_sys::Event::new("agentloft-sign-out")
        {
            let _ = window.dispatch_event(&event);
        }
    }

    fn storage() -> Option<web_sys::Storage> {
        web_sys::window()?.local_storage().ok().flatten()
    }

    pub fn load_session(_paths: &Paths) -> Option<Vec<u8>> {
        storage()?
            .get_item(SESSION_KEY)
            .ok()
            .flatten()
            .map(String::into_bytes)
    }

    pub fn save_session(_paths: &Paths, json: &[u8]) {
        if let (Some(storage), Ok(text)) = (storage(), std::str::from_utf8(json)) {
            let _ = storage.set_item(SESSION_KEY, text);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_are_read_from_the_bytes_first() {
        use gpui_kit::ImageFormat as F;
        let png = [0x89, b'P', b'N', b'G', 0x0d, 0x0a];
        // A PNG named .jpg is still a PNG.
        assert_eq!(image_format(Path::new("shot.jpg"), &png), Some(F::Png));
        assert_eq!(
            image_format(Path::new("x"), &[0xff, 0xd8, 0xff, 0xe0]),
            Some(F::Jpeg)
        );
        assert_eq!(
            image_format(Path::new("logo.svg"), b"<svg xmlns='x'/>"),
            Some(F::Svg)
        );
        assert_eq!(
            image_format(Path::new("noext"), b"  <svg xmlns='x'/>"),
            Some(F::Svg)
        );
        assert_eq!(image_format(Path::new("notes.txt"), b"hello"), None);
    }

    #[test]
    fn blob_ratio_reads_png_dimensions() {
        // Minimal 16×8 PNG header (IHDR width=16, height=8).
        let mut png = vec![
            0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, // signature
            0x00, 0x00, 0x00, 0x0d, b'I', b'H', b'D', b'R', // IHDR
            0x00, 0x00, 0x00, 0x10, // width = 16
            0x00, 0x00, 0x00, 0x08, // height = 8
            0x08, 0x02, 0x00, 0x00, 0x00, // bit depth, color, etc.
        ];
        png.extend_from_slice(&[0u8; 4]);
        assert_eq!(blob_ratio(&png), Some(2.0));
        assert_eq!(blob_ratio(b"not an image"), None);
    }
}

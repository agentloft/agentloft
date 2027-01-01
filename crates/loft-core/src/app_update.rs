//! Newer releases of Agentloft itself: what GitHub Releases has, what
//! changed in them, and this platform's download.
//!
//! The daemon only looks and downloads. Installing replaces the daemon too
//! (Windows' installer ends it and everything it started), so that is the
//! app's part (`loft_client::update`).
//!
//! A download counts only once its SHA-256 is the one GitHub lists for the
//! file; it is then renamed into `<home>/updates/<version>/`, so a file with
//! its final name is always a whole, checked one.

use crate::{Core, CoreResult, internal, lock};
use loft_protocol::{AppUpdateInfo, ErrorBody, ErrorCode, ReleaseNotes};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Fetches a URL into a file (at most this many bytes), calls the progress
/// callback with bytes written so far, and answers its SHA-256 in lowercase
/// hex.
pub type Downloader =
    Arc<dyn Fn(&str, &Path, u64, &dyn Fn(u64)) -> anyhow::Result<String> + Send + Sync>;

/// Where Agentloft's releases are listed.
pub const FEED: &str = "https://api.github.com/repos/agentloft/agentloft/releases?per_page=20";
/// Where their files are.
const DOWNLOADS: &str = "https://github.com/agentloft/agentloft/releases/download/";

/// How long an answer is kept (GitHub allows 60 asks an hour per address).
const FRESH: Duration = Duration::from_secs(60 * 60);
/// Largest download accepted (they are 60–90 MB).
const MAX_DOWNLOAD: u64 = 400 * 1024 * 1024;
/// Bounds on the notes in one answer.
const MAX_NOTES: usize = 10;
const MAX_NOTES_LEN: usize = 8 * 1024;

/// This platform's file in a release, if releases have one.
fn asset_name() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => Some("Agentloft-macos-arm64.dmg"),
        ("windows", "x86_64") => Some("Agentloft-windows-x64-setup.exe"),
        ("linux", "x86_64") => Some("Agentloft-linux-x64.tar.gz"),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq)]
struct Asset {
    name: &'static str,
    url: String,
    size: u64,
    sha256: String,
}

#[derive(Debug, Clone)]
struct Found {
    info: AppUpdateInfo,
    asset: Option<Asset>,
}

type DownloadProgress = Arc<Mutex<Option<(String, Arc<AtomicU64>)>>>;

#[derive(Default)]
pub(crate) struct AppUpdates {
    last: Mutex<Option<(Instant, Found)>>,
    /// One download at a time: a second ask waits and finds the file.
    downloading: tokio::sync::Mutex<()>,
    /// Active download's version and bytes written so far.
    progress: DownloadProgress,
}

/// Clears `progress` when the blocking download ends (even on error or panic).
struct ClearProgress(DownloadProgress);

impl Drop for ClearProgress {
    fn drop(&mut self) {
        *lock(&self.0) = None;
    }
}

/// The "What's new" part of a release's text (the rest says how to install
/// it). `None` for a release from before they had one.
fn whats_new(body: &str) -> Option<String> {
    let mut lines = body
        .lines()
        .skip_while(|l| !l.trim().eq_ignore_ascii_case("## what's new"));
    lines.next()?;
    let text = lines
        .take_while(|l| !l.starts_with("## "))
        .collect::<Vec<_>>()
        .join("\n");
    let text = text.trim();
    let mut end = text.len().min(MAX_NOTES_LEN);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    (!text.is_empty()).then(|| text[..end].to_owned())
}

/// Only this project's own release files (or, for a stand-in feed on this
/// computer, that feed's).
fn trusted(url: &str, feed: &str) -> bool {
    if feed == FEED {
        return url.starts_with(DOWNLOADS);
    }
    feed.starts_with("http://127.0.0.1:")
        && feed.splitn(4, '/').take(3).eq(url.splitn(4, '/').take(3))
}

fn parse(current: &str, body: &str, feed: &str) -> CoreResult<Found> {
    let unreadable = || ErrorBody::new(ErrorCode::Internal, "Couldn't read release metadata.");
    let releases: Vec<serde_json::Value> = serde_json::from_str(body).map_err(|_| unreadable())?;
    let text = |v: &serde_json::Value, key: &str| {
        v.get(key)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    let mut published: Vec<(String, &serde_json::Value)> = releases
        .iter()
        .filter(|r| {
            ["draft", "prerelease"]
                .iter()
                .all(|k| r.get(k).and_then(|v| v.as_bool()) != Some(true))
        })
        .filter_map(|r| Some((text(r, "tag_name")?.trim_start_matches('v').to_owned(), r)))
        // A version becomes a folder's name.
        .filter(|(v, _)| {
            v.starts_with(|c: char| c.is_ascii_digit())
                && v.chars().all(|c| c.is_ascii_alphanumeric() || c == '.')
        })
        .collect();
    // Newest first.
    published.sort_by(|(a, _), (b, _)| {
        if crate::agent_updates::is_newer(a, b) {
            std::cmp::Ordering::Less
        } else if crate::agent_updates::is_newer(b, a) {
            std::cmp::Ordering::Greater
        } else {
            std::cmp::Ordering::Equal
        }
    });
    let notes = |version: &str, r: &serde_json::Value| ReleaseNotes {
        version: version.to_owned(),
        date: text(r, "published_at").map(|d| d.chars().take(10).collect()),
        url: text(r, "html_url"),
        changes: text(r, "body").and_then(|b| whats_new(&b)),
    };
    let latest = published.first();
    let update_available = latest.is_some_and(|(v, _)| crate::agent_updates::is_newer(v, current));
    let asset = latest.filter(|_| update_available).and_then(|(_, r)| {
        let name = asset_name()?;
        let a = r
            .get("assets")?
            .as_array()?
            .iter()
            .find(|a| a.get("name").and_then(|n| n.as_str()) == Some(name))?;
        // Without a sum there is nothing to check a download against.
        let sha256 = text(a, "digest")?
            .strip_prefix("sha256:")?
            .to_ascii_lowercase();
        let url = text(a, "browser_download_url")?;
        (sha256.len() == 64 && trusted(&url, feed)).then_some(Asset {
            name,
            url,
            size: a.get("size").and_then(|s| s.as_u64())?,
            sha256,
        })
    });
    Ok(Found {
        info: AppUpdateInfo {
            current: current.to_owned(),
            latest: latest.map(|(v, _)| v.clone()),
            url: latest.and_then(|(_, r)| text(r, "html_url")),
            update_available,
            notes: published
                .iter()
                .take_while(|(v, _)| crate::agent_updates::is_newer(v, current))
                .take(MAX_NOTES)
                .map(|(v, r)| notes(v, r))
                .collect(),
            current_notes: published
                .iter()
                .find(|(v, _)| v == current)
                .map(|(v, r)| notes(v, r)),
            download_size: asset.as_ref().map(|a| a.size),
            downloaded: false,
            downloaded_bytes: None,
        },
        asset,
    })
}

impl Core {
    fn app_update_file(&self, version: &str, asset: &Asset) -> PathBuf {
        self.opts.updates_dir.join(version).join(asset.name)
    }

    async fn find_app_update(&self, force: bool) -> CoreResult<Found> {
        let current = env!("CARGO_PKG_VERSION");
        let Some(fetch) = self.opts.fetch.clone() else {
            return Ok(Found {
                info: AppUpdateInfo {
                    current: current.to_owned(),
                    ..AppUpdateInfo::default()
                },
                asset: None,
            });
        };
        let last = lock(&self.app_updates.last).clone();
        if !force
            && let Some((at, found)) = last
            && at.elapsed() < FRESH
        {
            return Ok(found);
        }
        let feed = self.opts.update_feed.clone();
        let found = tokio::task::spawn_blocking(move || {
            let body = fetch(&feed).map_err(|e| {
                ErrorBody::new(
                    ErrorCode::Internal,
                    format!("Couldn't check for updates: {e}"),
                )
            })?;
            parse(current, &body, &feed)
        })
        .await
        .map_err(internal)??;
        *lock(&self.app_updates.last) = Some((Instant::now(), found.clone()));
        Ok(found)
    }

    /// Whether a newer Agentloft is out, and what changed.
    pub(crate) async fn check_app_update(&self, force: bool) -> CoreResult<AppUpdateInfo> {
        let Found { mut info, asset } = self.find_app_update(force).await?;
        if let (Some(version), Some(asset)) = (&info.latest, &asset) {
            info.downloaded = self.app_update_file(version, asset).is_file();
            if !info.downloaded {
                info.downloaded_bytes = lock(&self.app_updates.progress)
                    .as_ref()
                    .filter(|(v, _)| v == version)
                    .map(|(_, bytes)| bytes.load(Ordering::Relaxed));
            }
        }
        Ok(info)
    }

    /// Download release `version` for this platform, checked, unless it
    /// already is. Answers where it is.
    pub(crate) async fn download_app_update(&self, version: &str) -> CoreResult<PathBuf> {
        let refuse = |m: &str| ErrorBody::new(ErrorCode::Unsupported, m);
        let found = self.find_app_update(false).await?;
        if !found.info.update_available || found.info.latest.as_deref() != Some(version) {
            return Err(refuse("That release is no longer the latest. Check again."));
        }
        let asset = found.asset.ok_or_else(|| {
            refuse("This release has no download Agentloft can check for this computer.")
        })?;
        let download = self
            .opts
            .download
            .clone()
            .ok_or_else(|| refuse("Downloads are off."))?;
        let _one = self.app_updates.downloading.lock().await;
        let file = self.app_update_file(version, &asset);
        if file.is_file() {
            return Ok(file);
        }
        let bytes = Arc::new(AtomicU64::new(0));
        *lock(&self.app_updates.progress) = Some((version.to_owned(), bytes.clone()));
        let progress = self.app_updates.progress.clone();
        let dir = self.opts.updates_dir.clone();
        tokio::task::spawn_blocking(move || {
            let _clear = ClearProgress(progress);
            let failed = |e: &dyn std::fmt::Display| {
                ErrorBody::new(
                    ErrorCode::Internal,
                    format!("Couldn't download the update: {e}"),
                )
            };
            let folder = file.parent().unwrap_or(&dir);
            // Earlier releases' downloads are of no more use.
            for old in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                if old.path().is_dir() {
                    let _ = std::fs::remove_dir_all(old.path());
                }
            }
            std::fs::create_dir_all(folder).map_err(|e| failed(&e))?;
            let part = folder.join("download.part");
            let on_progress = |done: u64| bytes.store(done, Ordering::Relaxed);
            let done = download(&asset.url, &part, MAX_DOWNLOAD, &on_progress)
                .map_err(|e| failed(&e))
                .and_then(|sum| {
                    if sum.eq_ignore_ascii_case(&asset.sha256) {
                        std::fs::rename(&part, &file).map_err(|e| failed(&e))
                    } else {
                        Err(failed(
                            &"the file didn't match its checksum, so it was thrown away.",
                        ))
                    }
                });
            if done.is_err() {
                let _ = std::fs::remove_file(&part);
            }
            done.map(|()| file)
        })
        .await
        .map_err(internal)?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn release(tag: &str, body: &str) -> serde_json::Value {
        let sum = "AB".repeat(32);
        json!({
            "tag_name": tag, "body": body, "published_at": "2026-12-26T23:03:01Z",
            "html_url": format!("https://github.com/agentloft/agentloft/releases/tag/{tag}"),
            "assets": [{
                "name": asset_name().unwrap_or("none"), "size": 5,
                "digest": format!("sha256:{sum}"),
                "browser_download_url": format!("{DOWNLOADS}{tag}/file"),
            }],
        })
    }

    #[test]
    fn lists_what_changed_since_this_version() {
        let mut pre = release("v0.4.0", "");
        pre["prerelease"] = json!(true);
        let body = json!([
            release("v0.2.0", "## What's new\n\n- Two\n\n## Install\n\nRun it."),
            pre,
            release("v0.10.0", "## What's new\r\n- Ten\r\n"),
            release("v0.1.0", "## What's new\n- One"),
            release("v0.3.0", "Only how to install it."),
            release("v../../x", ""),
        ])
        .to_string();
        let found = parse("0.1.0", &body, FEED).unwrap();
        let info = &found.info;
        assert!(info.update_available);
        assert_eq!(info.latest.as_deref(), Some("0.10.0"));
        let notes: Vec<_> = info
            .notes
            .iter()
            .map(|n| (n.version.as_str(), n.changes.as_deref()))
            .collect();
        assert_eq!(
            notes,
            [
                ("0.10.0", Some("- Ten")),
                ("0.3.0", None),
                ("0.2.0", Some("- Two"))
            ]
        );
        assert_eq!(info.notes[0].date.as_deref(), Some("2026-12-26"));
        let mine = info.current_notes.as_ref().unwrap();
        assert_eq!(mine.changes.as_deref(), Some("- One"));
        if asset_name().is_some() {
            assert_eq!(info.download_size, Some(5));
        }

        let found = parse("0.10.0", &body, FEED).unwrap();
        assert!(!found.info.update_available && found.info.notes.is_empty());
        assert_eq!(found.asset, None);
        assert!(parse("0.1.0", "{}", FEED).is_err());
    }

    #[test]
    fn only_checkable_files_from_our_releases() {
        let with = |key: &str, value: serde_json::Value| {
            let mut r = release("v9.0.0", "");
            r["assets"][0][key] = value;
            parse("0.1.0", &json!([r]).to_string(), FEED).unwrap().asset
        };
        assert_eq!(with("digest", json!(null)), None);
        assert_eq!(with("digest", json!("sha256:12")), None);
        assert_eq!(
            with(
                "browser_download_url",
                json!("https://example.com/setup.exe")
            ),
            None
        );
        let feed = "http://127.0.0.1:9/feed";
        assert!(trusted("http://127.0.0.1:9/x.exe", feed));
        assert!(!trusted("http://127.0.0.1:99/x.exe", feed));
        assert!(!trusted(
            "https://example.com/x",
            "https://example.com/feed"
        ));
    }
}

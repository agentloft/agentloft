//! Installing a newer Agentloft over this one, with the file the daemon
//! downloaded and checked (`Request::DownloadAppUpdate`).
//!
//! The app does it, not the daemon: the daemon is replaced too, and
//! Windows' installer ends it with everything it started.
//!
//! - **Windows**: the release's own installer, silently, into the folder
//!   the app is in. It can't replace files in use, so the caller has the
//!   daemon stop first (which it refuses while agents work) and quits; the
//!   installer opens the app again (`/RELAUNCH=1`, packaging/windows).
//! - **macOS**: the bundle in the .dmg takes this one's place.
//! - **Linux**: the archive's `install.sh`, with this install's prefix.
//!
//! On the last two a running daemon keeps its old files until it is idle
//! (`connect_or_spawn` replaces it), so nothing has to stop first.

use anyhow::{Context as _, Result, bail};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

/// How this copy of Agentloft was installed, when it can be replaced.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Install {
    /// By the installer, into this folder.
    Windows(PathBuf),
    /// This `.app`.
    Mac(PathBuf),
    /// By `install.sh`, under this prefix.
    Linux(PathBuf),
    /// A debug build trying the steps out: nothing is replaced
    /// (`AGENTLOFT_FAKE_INSTALL=1`).
    Fake,
}

fn install() -> Option<&'static Install> {
    static INSTALL: OnceLock<Option<Install>> = OnceLock::new();
    INSTALL
        .get_or_init(|| {
            if cfg!(debug_assertions) && std::env::var_os("AGENTLOFT_FAKE_INSTALL").is_some() {
                return Some(Install::Fake);
            }
            if loft_config::is_dev_build() {
                return None;
            }
            let exe = loft_config::canonicalize(std::env::current_exe().ok()?).ok()?;
            let found = locate(&exe)?;
            let folder = match &found {
                Install::Windows(dir) => dir.as_path(),
                Install::Mac(app) => app.parent()?,
                Install::Linux(prefix) => prefix.as_path(),
                Install::Fake => return None,
            };
            writable(folder).then_some(found)
        })
        .as_ref()
}

/// Which install the program at `exe` belongs to. A portable copy, a build
/// folder or a system package is none of them.
fn locate(exe: &Path) -> Option<Install> {
    let dir = exe.parent()?;
    if cfg!(windows) {
        // Inno Setup's uninstaller sits beside the app.
        return dir
            .join("unins000.exe")
            .is_file()
            .then(|| Install::Windows(dir.to_path_buf()));
    }
    if cfg!(target_os = "macos") {
        let app = dir.parent()?.parent()?;
        let text = app.to_string_lossy();
        // Run from the .dmg, or from the copy macOS makes of a quarantined
        // app: neither is where it is installed.
        let elsewhere = text.starts_with("/Volumes/") || text.contains("/AppTranslocation/");
        return (dir.ends_with("Contents/MacOS")
            && app.extension().is_some_and(|e| e == "app")
            && !elsewhere)
            .then(|| Install::Mac(app.to_path_buf()));
    }
    if !dir.ends_with("share/agentloft/bin") {
        return None;
    }
    Some(Install::Linux(dir.ancestors().nth(3)?.to_path_buf()))
}

fn writable(folder: &Path) -> bool {
    let probe = folder.join(format!(".agentloft-update-{}", std::process::id()));
    let ok = std::fs::write(&probe, b"").is_ok();
    let _ = std::fs::remove_file(&probe);
    ok
}

/// Whether this copy can be replaced with a newer one from here.
pub fn can_install() -> bool {
    install().is_some()
}

/// Whether the daemon has to stop before [`start`].
pub fn needs_idle_daemon() -> bool {
    matches!(install(), Some(Install::Windows(_) | Install::Fake))
}

/// What [`start`] is doing right now, for the progress notice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallStep {
    /// Opening or unpacking the downloaded disk image or archive.
    Unpacking,
    /// Copying the new version into place.
    Installing,
    /// Launching the new version and quitting this one.
    Restarting,
}

/// Put the release in `file` in this one's place and have it open once this
/// process has ended: the caller quits when this succeeds. Blocking.
pub fn start(file: &Path, mut on_step: impl FnMut(InstallStep)) -> Result<()> {
    match install().context("this copy of Agentloft can't be updated from here")? {
        Install::Windows(dir) => {
            on_step(InstallStep::Restarting);
            let log = file.with_file_name("install.log");
            let mut cmd = Command::new(file);
            cmd.args(["/VERYSILENT", "/SUPPRESSMSGBOXES", "/NORESTART", "/SP-"])
                .arg("/RELAUNCH=1")
                .arg(format!("/LOG={}", log.display()))
                .arg(format!("/DIR={}", dir.display()));
            spawn(cmd)
        }
        Install::Mac(app) => {
            replace_bundle(file, app, &mut on_step)?;
            on_step(InstallStep::Restarting);
            relaunch(Path::new("/usr/bin/open"), Some(app))
        }
        Install::Linux(prefix) => {
            run_install_script(file, prefix, &mut on_step)?;
            on_step(InstallStep::Restarting);
            relaunch(&prefix.join("share/agentloft/bin/agentloft"), None)
        }
        Install::Fake => {
            on_step(InstallStep::Installing);
            std::fs::copy(file, file.with_file_name("installed"))?;
            on_step(InstallStep::Restarting);
            Ok(())
        }
    }
}

fn spawn(mut cmd: Command) -> Result<()> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    crate::local::detach(&mut cmd);
    cmd.spawn().context("couldn't start the installer")?;
    Ok(())
}

/// Run `program` (with `arg`) as soon as this process is gone.
fn relaunch(program: &Path, arg: Option<&Path>) -> Result<()> {
    let mut cmd = Command::new("/bin/sh");
    cmd.arg("-c")
        .arg("while kill -0 \"$1\" 2>/dev/null; do sleep 0.2; done; shift; exec \"$@\"")
        .arg("agentloft-update")
        .arg(std::process::id().to_string())
        .arg(program)
        .args(arg);
    spawn(cmd)
}

fn run(cmd: &mut Command, what: &str) -> Result<()> {
    let out = cmd
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("couldn't {what}"))?;
    if !out.status.success() {
        let said = String::from_utf8_lossy(&out.stderr);
        bail!("couldn't {what}: {}", said.trim());
    }
    Ok(())
}

/// Copy the bundle in `dmg` beside `app`, then swap the two.
fn replace_bundle(dmg: &Path, app: &Path, on_step: &mut impl FnMut(InstallStep)) -> Result<()> {
    let folder = app.parent().context("the app has no folder")?;
    let name = app.file_name().context("the app has no name")?;
    let beside = |state: &str| folder.join(format!(".{}.{state}", name.to_string_lossy()));
    let (new, old) = (beside("new"), beside("old"));
    let mount = dmg.with_file_name("mounted");
    std::fs::create_dir_all(&mount)?;
    on_step(InstallStep::Unpacking);
    run(
        Command::new("/usr/bin/hdiutil")
            .args([
                "attach",
                "-nobrowse",
                "-readonly",
                "-noautoopen",
                "-mountpoint",
            ])
            .arg(&mount)
            .arg(dmg),
        "open the download",
    )?;
    let _ = std::fs::remove_dir_all(&new);
    on_step(InstallStep::Installing);
    let copied = run(
        Command::new("/usr/bin/ditto")
            .arg(mount.join("Agentloft.app"))
            .arg(&new),
        "copy the new version",
    );
    let _ = run(
        Command::new("/usr/bin/hdiutil")
            .args(["detach", "-force"])
            .arg(&mount),
        "close the download",
    );
    let whole = copied.and_then(|()| {
        let bin = new.join("Contents/MacOS");
        if bin.join("agentloft").is_file() && bin.join("agentloftd").is_file() {
            Ok(())
        } else {
            bail!("the download has no Agentloft in it")
        }
    });
    if let Err(err) = whole {
        let _ = std::fs::remove_dir_all(&new);
        return Err(err);
    }
    swap(&new, app, &old)
}

/// Move `new` to `current`, putting the old one back if that fails.
fn swap(new: &Path, current: &Path, old: &Path) -> Result<()> {
    let _ = std::fs::remove_dir_all(old);
    std::fs::rename(current, old).context("couldn't move the old version aside")?;
    if let Err(err) = std::fs::rename(new, current) {
        let _ = std::fs::rename(old, current);
        return Err(err).context("couldn't put the new version in place");
    }
    let _ = std::fs::remove_dir_all(old);
    Ok(())
}

fn run_install_script(
    archive: &Path,
    prefix: &Path,
    on_step: &mut impl FnMut(InstallStep),
) -> Result<()> {
    let dir = archive.with_file_name("unpacked");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    on_step(InstallStep::Unpacking);
    run(
        Command::new("tar")
            .arg("-xzf")
            .arg(archive)
            .arg("-C")
            .arg(&dir),
        "unpack the download",
    )?;
    on_step(InstallStep::Installing);
    let done = run(
        Command::new("/bin/sh")
            .arg(dir.join("agentloft/install.sh"))
            .env("PREFIX", prefix),
        "install the new version",
    );
    let _ = std::fs::remove_dir_all(&dir);
    done
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_build_folder_is_no_install() {
        let exe = std::env::current_exe().unwrap();
        assert_eq!(locate(&exe), None);
    }

    #[cfg(windows)]
    #[test]
    fn the_installer_leaves_its_uninstaller() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("agentloft.exe");
        assert_eq!(locate(&exe), None);
        std::fs::write(dir.path().join("unins000.exe"), "").unwrap();
        assert_eq!(locate(&exe), Some(Install::Windows(dir.path().into())));
    }

    #[test]
    fn a_swap_that_fails_puts_the_old_one_back() {
        let dir = tempfile::tempdir().unwrap();
        let at = |n: &str| dir.path().join(n);
        std::fs::create_dir(at("app")).unwrap();
        std::fs::write(at("app").join("v"), "1").unwrap();
        assert!(swap(&at("missing"), &at("app"), &at("old")).is_err());
        assert_eq!(std::fs::read_to_string(at("app").join("v")).unwrap(), "1");
        std::fs::create_dir(at("new")).unwrap();
        std::fs::write(at("new").join("v"), "2").unwrap();
        swap(&at("new"), &at("app"), &at("old")).unwrap();
        assert_eq!(std::fs::read_to_string(at("app").join("v")).unwrap(), "2");
        assert!(!at("old").exists() && !at("new").exists());
    }

    /// The real steps on a made-up bundle in a real .dmg.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_dmg_replaces_the_bundle() {
        let dir = tempfile::tempdir().unwrap();
        let bundle = |app: &Path, version: &str| {
            let bin = app.join("Contents/MacOS");
            std::fs::create_dir_all(&bin).unwrap();
            std::fs::write(bin.join("agentloft"), version).unwrap();
            std::fs::write(bin.join("agentloftd"), version).unwrap();
        };
        let app = dir.path().join("Applications/Agentloft.app");
        bundle(&app, "1");
        assert_eq!(
            locate(&app.join("Contents/MacOS/agentloft")),
            Some(Install::Mac(app.clone()))
        );
        bundle(&dir.path().join("image/Agentloft.app"), "2");
        let dmg = dir.path().join("Agentloft.dmg");
        run(
            Command::new("/usr/bin/hdiutil")
                .args(["create", "-quiet", "-fs", "HFS+", "-volname", "Agentloft"])
                .arg("-srcfolder")
                .arg(dir.path().join("image"))
                .arg(&dmg),
            "make a test image",
        )
        .unwrap();
        replace_bundle(&dmg, &app, &mut |_| {}).unwrap();
        let now = std::fs::read_to_string(app.join("Contents/MacOS/agentloft")).unwrap();
        assert_eq!(now, "2");
        assert_eq!(std::fs::read_dir(app.parent().unwrap()).unwrap().count(), 1);
    }

    /// The real install.sh on a made-up release.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_archive_replaces_the_install() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("agentloft");
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packaging/linux");
        for folder in [
            "bin",
            "web",
            "share/applications",
            "share/icons/hicolor/16x16/apps",
        ] {
            std::fs::create_dir_all(from.join(folder)).unwrap();
        }
        let desktop = "dev.agentloft.Agentloft.desktop";
        std::fs::copy(repo.join("install.sh"), from.join("install.sh")).unwrap();
        std::fs::copy(
            repo.join(desktop),
            from.join("share/applications").join(desktop),
        )
        .unwrap();
        let icon = "share/icons/hicolor/16x16/apps/dev.agentloft.Agentloft.png";
        std::fs::write(from.join(icon), "").unwrap();
        std::fs::write(from.join("bin/agentloft"), "2").unwrap();
        std::fs::write(from.join("bin/agentloftd"), "2").unwrap();
        let archive = dir.path().join("a.tar.gz");
        run(
            Command::new("tar")
                .arg("-C")
                .arg(dir.path())
                .arg("-czf")
                .arg(&archive)
                .arg("agentloft"),
            "make a test archive",
        )
        .unwrap();
        let prefix = dir.path().join("prefix");
        let exe = prefix.join("share/agentloft/bin/agentloft");
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::write(&exe, "1").unwrap();
        assert_eq!(locate(&exe), Some(Install::Linux(prefix.clone())));
        run_install_script(&archive, &prefix, &mut |_| {}).unwrap();
        assert_eq!(std::fs::read_to_string(&exe).unwrap(), "2");
    }
}

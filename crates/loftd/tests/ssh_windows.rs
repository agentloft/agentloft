//! What another computer's Agentloft runs here over SSH
//! (`loft_client::ssh::WINDOWS_COMMAND`), run the way Windows' SSH server
//! runs it: handed whole to `cmd`, or to PowerShell where that is the shell.
#![cfg(windows)]

use loft_client::Client;
use loft_client::ssh::WINDOWS_COMMAND;
use loft_config::Paths;
use loft_harness::Harness;
use loft_protocol::*;
use loftd::{Daemon, DaemonOptions};
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use tokio::process::Command;

/// `shell /c "<command>"`, as sshd starts it, for a user whose local
/// application data is `local`.
fn as_sshd(shell: &str, local: &Path, home: &Path) -> Command {
    let mut cmd = Command::new(shell);
    if shell == "cmd" {
        cmd.raw_arg(format!("/c \"{WINDOWS_COMMAND}\""));
    } else {
        cmd.arg("-c").arg(WINDOWS_COMMAND);
    }
    let system = std::env::var("SystemRoot").unwrap();
    cmd.env("LOCALAPPDATA", local)
        .env("AGENTLOFT_HOME", home)
        // An Agentloft on this computer's own PATH is never the one found.
        .env(
            "PATH",
            format!("{system}\\System32;{system}\\System32\\WindowsPowerShell\\v1.0"),
        )
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    cmd
}

#[tokio::test]
async fn the_bridge_is_found_and_joined_from_either_shell() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::new(dir.path().join("agentloft"));
    let harnesses: Vec<Arc<dyn Harness>> = vec![Arc::new(loft_harness::fake::FakeHarness)];
    let daemon = Daemon::start(DaemonOptions {
        paths: paths.clone(),
        harnesses,
        capture_login_env: false,
        check_agent_updates: false,
        mcp_bridge: None,
        web_bundle: None,
        device_backends: Some(Vec::new()),
    })
    .await
    .unwrap();

    // Where the installer puts it, for a user with a space in their name.
    let local = dir.path().join("Some One").join("Local");
    let app = local.join("Programs").join("Agentloft");
    std::fs::create_dir_all(&app).unwrap();
    std::fs::copy(env!("CARGO_BIN_EXE_agentloftd"), app.join("agentloftd.exe")).unwrap();

    for shell in ["cmd", "powershell"] {
        let mut child = as_sshd(shell, &local, &paths.home).spawn().unwrap();
        let stream = tokio::io::join(child.stdout.take().unwrap(), child.stdin.take().unwrap());
        let (client, _events) = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            Client::connect_over(stream, ClientKind::RemoteUi, "test", &[]),
        )
        .await
        .unwrap_or_else(|_| panic!("{shell}: no answer"))
        .unwrap_or_else(|err| panic!("{shell}: {err:#}"));
        match client.request(Request::UiFiles { known: None }).await {
            Ok(Response::UiFiles { files: Some(files) }) => {
                assert_eq!(Path::new(&files.home), paths.home, "{shell}");
            }
            other => panic!("{shell}: unexpected: {other:?}"),
        }
        drop(client);
        // The bridge ends with its client, so its program can be deleted.
        let ended = tokio::time::timeout(std::time::Duration::from_secs(10), child.wait()).await;
        assert!(ended.is_ok(), "{shell}: the bridge outlived its client");
    }
    daemon.shutdown().await;
}

#[tokio::test]
async fn a_computer_without_agentloft_says_so() {
    let dir = tempfile::tempdir().unwrap();
    for shell in ["cmd", "powershell"] {
        let out = as_sshd(shell, dir.path(), dir.path())
            .output()
            .await
            .unwrap();
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(said.contains("agentloft-on-windows"), "{shell}: {said}");
        assert!(said.contains("agentloft-not-installed"), "{shell}: {said}");
        assert!(out.stdout.is_empty(), "{shell}: {out:?}");
    }
}

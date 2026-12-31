//! The native transport: length-prefixed JSON frames on the daemon's local
//! socket ([`crate::local`]), and starting the daemon when nothing is listening.

use crate::{Client, ClientEvent, Pending, disconnect, dispatch};
use anyhow::{Context as _, Result, bail};
use bytes::Bytes;
use futures::stream::SplitSink;
use futures::{SinkExt as _, StreamExt as _};
use loft_config::Paths;
use loft_protocol::{
    ClientKind, ClientMsg, ErrorBody, ErrorCode, Hello, MAX_FRAME_LEN, PROTOCOL_VERSION, Request,
    ServerMsg,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio_util::codec::{Framed, LengthDelimitedCodec};

impl Client {
    /// Connect and perform the hello handshake. Must run inside a tokio
    /// runtime (the I/O tasks are spawned on it).
    pub async fn connect(
        socket: &Path,
        kind: ClientKind,
        build: &str,
    ) -> Result<(Client, mpsc::UnboundedReceiver<ClientEvent>)> {
        Self::connect_with(socket, kind, build, &[]).await
    }

    /// Connect advertising `capabilities` (e.g. `"browser"`).
    pub async fn connect_with(
        socket: &Path,
        kind: ClientKind,
        build: &str,
        capabilities: &[&str],
    ) -> Result<(Client, mpsc::UnboundedReceiver<ClientEvent>)> {
        let stream = crate::local::connect(socket)
            .await
            .with_context(|| format!("connect {}", socket.display()))?;
        Self::connect_over(stream, kind, build, capabilities).await
    }

    /// Connect over any byte stream that reaches the daemon (its socket, or
    /// a bridge to it on another computer).
    pub async fn connect_over<S>(
        stream: S,
        kind: ClientKind,
        build: &str,
        capabilities: &[&str],
    ) -> Result<(Client, mpsc::UnboundedReceiver<ClientEvent>)>
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + 'static,
    {
        let codec = LengthDelimitedCodec::builder()
            .max_frame_length(MAX_FRAME_LEN)
            .new_codec();
        let (mut sink, mut source): (SplitSink<_, Bytes>, _) = Framed::new(stream, codec).split();

        let hello = ClientMsg::Hello(Hello {
            protocol_version: PROTOCOL_VERSION,
            client_kind: kind,
            client_build: build.to_owned(),
            capabilities: capabilities.iter().map(|c| (*c).to_owned()).collect(),
        });
        sink.send(Bytes::from(serde_json::to_vec(&hello)?)).await?;
        let welcome = match source.next().await {
            Some(Ok(frame)) => match serde_json::from_slice::<ServerMsg>(&frame)? {
                ServerMsg::Welcome(w) => w,
                ServerMsg::Fatal(e) => bail!("daemon refused connection: {e}"),
                other => bail!("unexpected first message: {other:?}"),
            },
            Some(Err(e)) => return Err(e.into()),
            None => bail!("daemon closed the connection during handshake"),
        };

        let pending: Pending = Arc::default();
        let (tx, mut out_rx) = mpsc::unbounded_channel::<ClientMsg>();
        // Dropped when the writer stops (it failed, or every handle to the
        // connection is gone): the reader then ends the connection too.
        let (writing, mut writer_done) = oneshot::channel::<()>();
        let writer_pending = pending.clone();
        tokio::spawn(async move {
            let _writing = writing;
            while let Some(msg) = out_rx.recv().await {
                let Ok(bytes) = serde_json::to_vec(&msg) else {
                    continue;
                };
                if bytes.len() > MAX_FRAME_LEN {
                    // Too large to send: that request fails, nothing else.
                    tracing::warn!(len = bytes.len(), "a request is too large to send");
                    if let ClientMsg::Request { id, .. } = msg {
                        crate::fail(
                            &writer_pending,
                            id,
                            ErrorBody::new(
                                ErrorCode::BadRequest,
                                format!(
                                    "This is too large to send ({} MB).",
                                    bytes.len().div_ceil(1024 * 1024)
                                ),
                            ),
                        );
                    }
                    continue;
                }
                if let Err(err) = sink.send(Bytes::from(bytes)).await {
                    tracing::warn!(%err, "couldn't write to agentloftd; reconnecting");
                    return;
                }
            }
        });

        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let reader_pending = pending.clone();
        tokio::spawn(async move {
            loop {
                let frame = tokio::select! {
                    frame = source.next() => frame,
                    // Requests no longer go out: a connection that only
                    // listens would look fine while nothing worked.
                    _ = &mut writer_done => break,
                };
                let frame = match frame {
                    Some(Ok(frame)) => frame,
                    Some(Err(err)) => {
                        tracing::warn!(%err, "couldn't read from agentloftd; reconnecting");
                        break;
                    }
                    None => break,
                };
                match serde_json::from_slice::<ServerMsg>(&frame) {
                    Ok(msg) => {
                        if !dispatch(msg, &reader_pending, &events_tx) {
                            break;
                        }
                    }
                    Err(err) => tracing::warn!(%err, "bad daemon frame"),
                }
            }
            disconnect(&reader_pending, &events_tx);
        });

        Ok((Client::new(tx, pending, welcome), events_rx))
    }
}

/// Where the daemon binary lives: `$AGENTLOFT_DAEMON_BIN`, else next to the
/// current executable (both ship in the same bundle / target dir).
pub fn daemon_binary() -> PathBuf {
    if let Some(p) = std::env::var_os("AGENTLOFT_DAEMON_BIN") {
        return PathBuf::from(p);
    }
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|d| d.join(DAEMON_FILE)))
        .unwrap_or_else(|| PathBuf::from(DAEMON_FILE))
}

/// The daemon's file name on this platform (`agentloftd.exe` on Windows).
const DAEMON_FILE: &str = if cfg!(windows) {
    "agentloftd.exe"
} else {
    "agentloftd"
};

/// Serialize stale-daemon restarts and cold daemon spawns per socket path so
/// restoring multiple windows at launch never spawns duplicate `agentloftd`
/// processes.
fn spawn_lock(socket: &Path) -> Arc<tokio::sync::Mutex<()>> {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>> = OnceLock::new();
    let mut map = LOCKS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    map.entry(socket.to_path_buf())
        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
        .clone()
}

/// Connect, starting the daemon (detached) if nothing is listening.
pub async fn connect_or_spawn(
    paths: &Paths,
    daemon_bin: &Path,
    kind: ClientKind,
    build: &str,
    capabilities: &[&str],
) -> Result<(Client, mpsc::UnboundedReceiver<ClientEvent>)> {
    let socket = paths.socket_file();
    // Fast lock-free path when a current daemon is already listening.
    if let Ok(conn) = Client::connect_with(&socket, kind, build, capabilities).await
        && !is_stale(conn.0.welcome(), daemon_bin)
    {
        return Ok(conn);
    }

    // Only one caller per socket restarts an outdated daemon or spawns a fresh one.
    let lock = spawn_lock(&socket);
    let _guard = lock.lock().await;

    if let Ok(conn) = Client::connect_with(&socket, kind, build, capabilities).await {
        if !is_stale(conn.0.welcome(), daemon_bin) {
            return Ok(conn);
        }
        // The daemon binary changed since it started (rebuild or app update).
        // Swap it if it's idle; with agents running, keep it for now.
        let pid = conn.0.welcome().daemon_pid;
        let asked = conn
            .0
            .request(Request::Shutdown {
                reason: loft_protocol::ShutdownReason::Upgrade,
            })
            .await;
        if asked.is_err() {
            tracing::info!(pid, "daemon is outdated but busy; using it until idle");
            return Ok(conn);
        }
        tracing::info!(pid, "restarting outdated agentloftd");
        drop(conn);
        // Wait for the old process itself to exit: it holds the home's lock
        // until it has stopped its agents, and the new daemon needs it.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        let mut wait_ms = 10u64;
        while process_alive(pid) {
            if tokio::time::Instant::now() >= deadline {
                anyhow::bail!("the outdated agentloftd (pid {pid}) didn't exit");
            }
            tokio::time::sleep(Duration::from_millis(wait_ms)).await;
            wait_ms = (wait_ms * 2).min(50);
        }
    }
    spawn_daemon(paths, daemon_bin)?;
    // Its first start after an update may have a large database to bring up to
    // date first.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let mut wait_ms = 5u64;
    loop {
        match Client::connect_with(&socket, kind, build, capabilities).await {
            Ok(conn) => return Ok(conn),
            Err(err) if tokio::time::Instant::now() >= deadline => {
                return Err(err).context("agentloftd did not come up within 30s");
            }
            Err(_) => {
                tokio::time::sleep(Duration::from_millis(wait_ms)).await;
                wait_ms = (wait_ms * 2).min(40);
            }
        }
    }
}

/// Whether `pid` is still running (signal 0 probes without signalling).
#[cfg(unix)]
#[allow(unsafe_code)]
fn process_alive(pid: u32) -> bool {
    let Ok(pid) = i32::try_from(pid) else {
        return false;
    };
    // SAFETY: kill(2) with signal 0 only checks existence and permission.
    let rc = unsafe { libc::kill(pid, 0) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(windows)]
#[allow(unsafe_code)]
fn process_alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    // SAFETY: a handle opened here is only queried and then closed.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return false;
        }
        let mut code = 0u32;
        let ok = GetExitCodeProcess(handle, &mut code) != 0;
        CloseHandle(handle);
        ok && code == STILL_ACTIVE as u32
    }
}

/// The running daemon's executable differs from the one we'd start.
fn is_stale(welcome: &loft_protocol::Welcome, daemon_bin: &Path) -> bool {
    match (
        welcome.daemon_exe_mtime_ms,
        loft_protocol::file_mtime_ms(daemon_bin),
    ) {
        (Some(running), Some(on_disk)) => running != on_disk,
        // A daemon from before this check existed is outdated by definition.
        (None, Some(_)) => true,
        // No binary to compare against (e.g. tests): keep it.
        (_, None) => false,
    }
}

fn spawn_daemon(paths: &Paths, daemon_bin: &Path) -> Result<()> {
    use std::process::{Command, Stdio};
    let mut cmd = Command::new(daemon_bin);
    cmd.arg("--home")
        .arg(&paths.home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    crate::local::detach(&mut cmd);
    let mut child = cmd
        .spawn()
        .with_context(|| format!("start {}", daemon_bin.display()))?;
    tracing::info!(pid = child.id(), "started agentloftd");
    // Reap it if it exits while we're alive (no zombie).
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

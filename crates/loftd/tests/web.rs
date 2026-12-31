//! Web access end to end (ADR-0016): a real daemon, its real listener on a
//! loopback port, and hand-written HTTP so every header is ours to forge.
// The tunnel tests need a shell-script `cloudflared`: Unix only.
#![cfg_attr(not(unix), allow(dead_code))]

use futures::{SinkExt as _, StreamExt as _};
use loft_client::Client;
use loft_config::Paths;
use loft_harness::Harness;
use loft_protocol::*;
use loftd::{Daemon, DaemonOptions};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

struct Fixture {
    daemon: Daemon,
    paths: Paths,
    dir: tempfile::TempDir,
    addr: SocketAddr,
}

/// A daemon with web access on a free loopback port. `extra` is appended
/// to the `[web]` section.
async fn start_with(extra: &str) -> Fixture {
    start_seeded(extra, |_| {}).await
}

/// [`start_with`], with `seed` writing into the home first.
async fn start_seeded(extra: &str, seed: impl FnOnce(&Paths)) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::new(dir.path().join("home"));
    std::fs::create_dir_all(&paths.home).unwrap();
    std::fs::write(
        paths.config_file(),
        format!("[web]\nenabled = true\nport = 0\n{extra}\n"),
    )
    .unwrap();
    seed(&paths);
    let bundle = dir.path().join("bundle");
    std::fs::create_dir_all(&bundle).unwrap();
    std::fs::write(bundle.join("index.html"), "<!doctype html><title>t</title>").unwrap();
    std::fs::write(bundle.join("boot.js"), "// boot").unwrap();
    std::fs::write(bundle.join("loft_web.js"), "// the app").unwrap();
    std::fs::write(bundle.join("loft_web_bg.wasm"), b"\0asm-plain").unwrap();
    std::fs::write(bundle.join("loft_web_bg.wasm.gz"), b"gzipped").unwrap();
    std::fs::write(bundle.join("loft_web_bg.wasm.br"), b"brotlied").unwrap();
    std::fs::write(dir.path().join("secret.txt"), "hunter2").unwrap();

    let harnesses: Vec<Arc<dyn Harness>> = vec![Arc::new(loft_harness::fake::FakeHarness)];
    let daemon = Daemon::start(DaemonOptions {
        paths: paths.clone(),
        harnesses,
        capture_login_env: false,
        check_agent_updates: false,
        mcp_bridge: None,
        web_bundle: Some(bundle),
        device_backends: Some(Vec::new()),
    })
    .await
    .unwrap();
    let addr = daemon
        .web
        .local_addr()
        .unwrap_or_else(|| SocketAddr::from(([127, 0, 0, 1], 0)));
    Fixture {
        daemon,
        paths,
        dir,
        addr,
    }
}

async fn start() -> Fixture {
    start_with("").await
}

impl Fixture {
    fn host(&self) -> String {
        self.addr.to_string()
    }

    fn origin(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// The pairing token, as the desktop app would show it in the link.
    fn token(&self) -> String {
        let url = self.daemon.web.status().pairing_url.unwrap();
        url.split_once("#token=").unwrap().1.to_owned()
    }

    /// Pair like our page does and return the session cookie (`name=value`).
    async fn pair(&self) -> String {
        let reply = self.pair_with(&self.token()).await;
        assert_eq!(reply.status, 200, "{reply:?}");
        let cookie = reply.header("set-cookie").unwrap();
        cookie.split(';').next().unwrap().to_owned()
    }

    async fn pair_with(&self, token: &str) -> Reply {
        let body = serde_json::json!({ "token": token }).to_string();
        send(
            self.addr,
            &request(
                "POST",
                "/api/pair",
                &[
                    ("Host", &self.host()),
                    ("Origin", &self.origin()),
                    ("Content-Type", "application/json"),
                ],
                &body,
            ),
        )
        .await
    }

    async fn get(&self, path: &str, headers: &[(&str, &str)]) -> Reply {
        let host = self.host();
        let mut all = vec![("Host", host.as_str())];
        all.extend_from_slice(headers);
        send(self.addr, &request("GET", path, &all, "")).await
    }

    /// Try to open the WebSocket with these headers.
    async fn ws(
        &self,
        headers: &[(&str, &str)],
    ) -> Result<tokio_tungstenite::WebSocketStream<TcpStream>, u16> {
        let mut req = format!("ws://{}/ws", self.addr)
            .into_client_request()
            .unwrap();
        for (name, value) in headers {
            req.headers_mut().insert(
                tokio_tungstenite::tungstenite::http::HeaderName::from_bytes(name.as_bytes())
                    .unwrap(),
                value.parse().unwrap(),
            );
        }
        let stream = TcpStream::connect(self.addr).await.unwrap();
        match tokio_tungstenite::client_async(req, stream).await {
            Ok((socket, _)) => Ok(socket),
            Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
                Err(response.status().as_u16())
            }
            Err(other) => panic!("{other:?}"),
        }
    }

    /// An open, greeted WebSocket for a freshly paired browser.
    async fn connected(&self) -> (Socket, String) {
        let (socket, cookie, _) = self.greeted().await;
        (socket, cookie)
    }

    /// The same, with what the daemon said this session may do.
    async fn greeted(&self) -> (Socket, String, RemoteAccess) {
        let cookie = self.pair().await;
        let mut socket = Socket(
            self.ws(&[("Cookie", &cookie), ("Origin", &self.origin())])
                .await
                .unwrap(),
        );
        socket
            .send(&ClientMsg::Hello(Hello {
                protocol_version: PROTOCOL_VERSION,
                // A browser can claim anything; the listener decides.
                client_kind: ClientKind::LocalUi,
                client_build: "test".into(),
                capabilities: vec!["browser".into()],
            }))
            .await;
        // A browser session is always told it is one, whatever it claimed.
        let access = match socket.recv().await {
            ServerMsg::Welcome(welcome) => welcome.remote.expect("a remote session"),
            other => panic!("{other:?}"),
        };
        (socket, cookie, access)
    }

    /// The desktop app's side: a local client on the Unix socket.
    async fn local(&self) -> Client {
        Client::connect(&self.paths.socket_file(), ClientKind::Test, "test")
            .await
            .unwrap()
            .0
    }
}

struct Socket(tokio_tungstenite::WebSocketStream<TcpStream>);

impl Socket {
    async fn send(&mut self, msg: &ClientMsg) {
        self.0
            .send(Message::text(serde_json::to_string(msg).unwrap()))
            .await
            .unwrap();
    }

    async fn next(&mut self) -> Option<Message> {
        loop {
            let message = tokio::time::timeout(Duration::from_secs(5), self.0.next())
                .await
                .expect("timed out waiting for the daemon")?;
            match message {
                Ok(Message::Ping(_) | Message::Pong(_)) => continue,
                Ok(message) => return Some(message),
                Err(_) => return None,
            }
        }
    }

    async fn recv(&mut self) -> ServerMsg {
        match self.next().await {
            Some(Message::Text(text)) => serde_json::from_str(&text).unwrap(),
            other => panic!("{other:?}"),
        }
    }

    async fn request(&mut self, id: u64, body: Request) -> Result<Response, ErrorBody> {
        self.send(&ClientMsg::Request { id, body }).await;
        loop {
            if let ServerMsg::Response { id: got, result } = self.recv().await
                && got == id
            {
                return result;
            }
        }
    }

    /// The close code the daemon ends the connection with.
    async fn closed(&mut self) -> Option<u16> {
        loop {
            match self.next().await {
                Some(Message::Close(frame)) => return frame.map(|f| u16::from(f.code)),
                Some(_) => continue,
                None => return None,
            }
        }
    }
}

#[derive(Debug)]
struct Reply {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Reply {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    fn json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.body).unwrap_or(serde_json::Value::Null)
    }
}

fn request(method: &str, path: &str, headers: &[(&str, &str)], body: &str) -> Vec<u8> {
    let mut out = format!("{method} {path} HTTP/1.1\r\n");
    for (name, value) in headers {
        out.push_str(&format!("{name}: {value}\r\n"));
    }
    if !body.is_empty() || method == "POST" {
        out.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    out.push_str("Connection: close\r\n\r\n");
    out.push_str(body);
    out.into_bytes()
}

/// Send raw bytes and read the whole reply.
async fn send(addr: SocketAddr, raw: &[u8]) -> Reply {
    let stream = TcpStream::connect(addr).await.unwrap();
    exchange(stream, raw).await
}

async fn exchange<S>(mut stream: S, raw: &[u8]) -> Reply
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    // The daemon may answer (and close) before a large request is all
    // written; that is not an error here.
    let _ = stream.write_all(raw).await;
    let mut bytes = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut bytes)).await;
    parse(&bytes)
}

fn parse(bytes: &[u8]) -> Reply {
    let split = bytes
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .unwrap_or(bytes.len());
    let head = String::from_utf8_lossy(&bytes[..split]).into_owned();
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .and_then(|l| l.split(' ').nth(1))
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let headers = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_owned(), v.trim().to_owned()))
        .collect();
    Reply {
        status,
        headers,
        body: bytes.get(split + 4..).unwrap_or_default().to_vec(),
    }
}

// ---------------------------------------------------------------------------
// Off by default; local by default
// ---------------------------------------------------------------------------

#[tokio::test]
async fn off_unless_enabled() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::new(dir.path().join("home"));
    let daemon = Daemon::start(DaemonOptions {
        paths: paths.clone(),
        harnesses: vec![],
        capture_login_env: false,
        check_agent_updates: false,
        mcp_bridge: None,
        web_bundle: None,
        device_backends: Some(Vec::new()),
    })
    .await
    .unwrap();
    let status = daemon.web.status();
    assert!(!status.enabled && !status.running);
    assert!(status.url.is_none() && status.pairing_url.is_none());
    assert!(daemon.web.local_addr().is_none());
    // Nothing was created for a feature that is off.
    assert!(!paths.web_dir().exists());
    daemon.shutdown().await;
}

/// Nothing takes connections at `addr` any more. Not asked just once: the
/// tests beside this one can hold a freed port for a moment (a daemon of
/// theirs given the same one, a child process caught between fork and exec).
async fn stops_answering(addr: SocketAddr) {
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    while TcpStream::connect(addr).await.is_ok() {
        assert!(
            std::time::Instant::now() < deadline,
            "{addr} still takes connections"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn listens_on_loopback_and_follows_the_config() {
    let f = start().await;
    let status = f.daemon.web.status();
    assert!(status.enabled && status.running, "{status:?}");
    assert!(f.addr.ip().is_loopback());
    assert!(!status.tls && !status.remote && !status.insecure_remote);
    assert_eq!(status.url.as_deref(), Some(f.origin().as_str()));
    assert!(status.bundle);

    // Turning it off in config.toml stops the listener…
    std::fs::write(f.paths.config_file(), "[web]\nenabled = false\n").unwrap();
    let local = f.local().await;
    local.request(Request::ReloadConfig).await.unwrap();
    assert!(!f.daemon.web.status().running);
    assert!(f.daemon.web.local_addr().is_none());
    stops_answering(f.addr).await;
    // …and on again brings it back.
    std::fs::write(f.paths.config_file(), "[web]\nenabled = true\nport = 0\n").unwrap();
    local.request(Request::ReloadConfig).await.unwrap();
    assert!(f.daemon.web.status().running);
    f.daemon.shutdown().await;
}

#[tokio::test]
async fn a_remote_address_without_tls_is_refused() {
    for bind in ["0.0.0.0", "::", "192.0.2.10"] {
        let f = start_with(&format!("bind = \"{bind}\"")).await;
        let status = f.daemon.web.status();
        assert!(status.enabled && !status.running, "{bind}: {status:?}");
        let error = status.error.unwrap();
        assert!(error.contains("TLS"), "{bind}: {error}");
        assert!(status.pairing_url.is_none());
        f.daemon.shutdown().await;
    }
    // Half a TLS setup is an error too, not a silent downgrade.
    let f = start_with("tls_cert = \"/nonexistent/cert.pem\"").await;
    assert!(!f.daemon.web.status().running);
    f.daemon.shutdown().await;
}

// ---------------------------------------------------------------------------
// Authentication
// ---------------------------------------------------------------------------

#[tokio::test]
async fn the_page_shell_is_public_and_the_app_is_not() {
    let f = start().await;
    for path in ["/", "/index.html", "/boot.js"] {
        assert_eq!(f.get(path, &[]).await.status, 200, "{path}");
    }
    for path in ["/loft_web.js", "/loft_web_bg.wasm"] {
        assert_eq!(f.get(path, &[]).await.status, 401, "{path}");
    }
    let session = f.get("/api/session", &[]).await;
    assert_eq!(session.status, 401);
    assert_eq!(session.json()["authenticated"], false);

    let cookie = f.pair().await;
    let app = f.get("/loft_web.js", &[("Cookie", &cookie)]).await;
    assert_eq!(app.status, 200);
    assert_eq!(app.text(), "// the app");
    let session = f.get("/api/session", &[("Cookie", &cookie)]).await;
    assert_eq!(session.json()["authenticated"], true);
    f.daemon.shutdown().await;
}

#[tokio::test]
async fn a_wrong_token_is_rejected() {
    let f = start().await;
    let token = f.token();
    for wrong in ["", "wrong", &token[1..], &format!("{token}0")] {
        let reply = f.pair_with(wrong).await;
        assert_eq!(reply.status, 401, "{wrong:?}");
        assert!(reply.header("set-cookie").is_none());
    }
    assert!(f.daemon.web.status().sessions.is_empty());
    f.daemon.shutdown().await;
}

#[tokio::test]
async fn the_token_only_counts_in_the_request_body() {
    let f = start().await;
    let token = f.token();
    // Not in the query, where it would end up in logs and history…
    let reply = f.get(&format!("/api/session?token={token}"), &[]).await;
    assert_eq!(reply.status, 401);
    let reply = f.get(&format!("/loft_web.js?token={token}"), &[]).await;
    assert_eq!(reply.status, 401);
    // …nor as a cookie or bearer: it buys a session, it isn't one.
    let as_cookie = format!("agentloft_session={token}");
    assert_eq!(
        f.get("/api/session", &[("Cookie", &as_cookie)])
            .await
            .status,
        401
    );
    let as_bearer = format!("Bearer {token}");
    assert_eq!(
        f.get("/api/session", &[("Authorization", &as_bearer)])
            .await
            .status,
        401
    );
    f.daemon.shutdown().await;
}

#[tokio::test]
async fn the_session_cookie_is_httponly_strict_and_not_the_token() {
    let f = start().await;
    let reply = f.pair_with(&f.token()).await;
    let cookie = reply.header("set-cookie").unwrap();
    assert!(cookie.starts_with("agentloft_session="), "{cookie}");
    for attr in ["HttpOnly", "SameSite=Strict", "Path=/", "Max-Age="] {
        assert!(cookie.contains(attr), "{attr} in {cookie}");
    }
    assert!(!cookie.contains("Domain"));
    assert!(!cookie.contains(&f.token()));
    // The secret isn't in the body either: page scripts never see it.
    assert!(reply.json().get("session").is_none());
    assert!(
        !reply
            .text()
            .contains(cookie.split(['=', ';']).nth(1).unwrap())
    );

    let sessions = f.daemon.web.status().sessions;
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].addr, "127.0.0.1");
    f.daemon.shutdown().await;
}

#[tokio::test]
async fn wrong_tokens_are_rate_limited() {
    let f = start().await;
    for _ in 0..5 {
        assert_eq!(f.pair_with("wrong").await.status, 401);
    }
    // Locked out: even the right token waits.
    let reply = f.pair_with(&f.token()).await;
    assert_eq!(reply.status, 429);
    let wait: u64 = reply.header("retry-after").unwrap().parse().unwrap();
    assert!((1..=60).contains(&wait), "{wait}");
    assert_eq!(reply.json()["error"], "rate_limited");
    assert!(reply.header("set-cookie").is_none());
    assert!(f.daemon.web.status().sessions.is_empty());
    f.daemon.shutdown().await;
}

#[tokio::test]
async fn logout_ends_the_session() {
    let f = start().await;
    let cookie = f.pair().await;
    let host = f.host();
    let origin = f.origin();
    let logout = |headers: Vec<(&'static str, String)>| {
        let headers: Vec<(String, String)> = headers
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v))
            .collect();
        async move {
            let refs: Vec<(&str, &str)> = headers
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .collect();
            send(f.addr, &request("POST", "/api/logout", &refs, "")).await
        }
    };
    // Another site can't sign the user out…
    let cross = logout(vec![
        ("Host", host.clone()),
        ("Cookie", cookie.clone()),
        ("Origin", "https://evil.example".into()),
    ])
    .await;
    assert_eq!(cross.status, 403);
    assert_eq!(
        f.get("/api/session", &[("Cookie", &cookie)]).await.status,
        200
    );
    // …our own page can.
    let own = logout(vec![
        ("Host", host),
        ("Cookie", cookie.clone()),
        ("Origin", origin),
    ])
    .await;
    assert_eq!(own.status, 200);
    assert!(own.header("set-cookie").unwrap().contains("Max-Age=0"));
    assert_eq!(
        f.get("/api/session", &[("Cookie", &cookie)]).await.status,
        401
    );
    f.daemon.shutdown().await;
}

// ---------------------------------------------------------------------------
// Browser attacks: DNS rebinding, cross-site requests, framing
// ---------------------------------------------------------------------------

#[tokio::test]
async fn an_unknown_host_is_refused() {
    let f = start().await;
    let port = f.addr.port();
    for host in [
        "evil.example".to_owned(),
        format!("evil.example:{port}"),
        format!("127.0.0.1.evil.example:{port}"),
        format!("localhost.evil.example:{port}"),
        String::new(),
    ] {
        let reply = send(f.addr, &request("GET", "/", &[("Host", &host)], "")).await;
        assert_eq!(reply.status, 403, "{host:?}");
        // Not even the public shell, and the refusal is still hardened.
        assert!(!reply.text().contains("doctype"));
        assert!(reply.header("content-security-policy").is_some());
    }
    // No Host at all, or two of them.
    let none = send(f.addr, &request("GET", "/", &[], "")).await;
    assert!(matches!(none.status, 400 | 403), "{none:?}");
    let two = send(
        f.addr,
        &request(
            "GET",
            "/",
            &[("Host", &f.host()), ("Host", "evil.example")],
            "",
        ),
    )
    .await;
    assert!(matches!(two.status, 400 | 403), "{two:?}");

    // Pairing through a rebound name fails even with the right token.
    let body = serde_json::json!({ "token": f.token() }).to_string();
    let rebound = send(
        f.addr,
        &request(
            "POST",
            "/api/pair",
            &[
                ("Host", "evil.example"),
                ("Origin", "http://evil.example"),
                ("Content-Type", "application/json"),
            ],
            &body,
        ),
    )
    .await;
    assert_eq!(rebound.status, 403);

    // The names a browser legitimately uses.
    for host in [format!("localhost:{port}"), f.host()] {
        let reply = send(f.addr, &request("GET", "/", &[("Host", &host)], "")).await;
        assert_eq!(reply.status, 200, "{host}");
    }
    f.daemon.shutdown().await;
}

#[tokio::test]
async fn extra_host_names_come_from_the_config() {
    let f = start_with("allowed_hosts = [\"desk.vpn.example\"]").await;
    let ok = send(
        f.addr,
        &request("GET", "/", &[("Host", "desk.vpn.example")], ""),
    )
    .await;
    assert_eq!(ok.status, 200);
    let other = send(
        f.addr,
        &request("GET", "/", &[("Host", "other.vpn.example")], ""),
    )
    .await;
    assert_eq!(other.status, 403);

    // Behind a TLS-terminating proxy the browser's origin is https: the
    // cookie is then Secure and host-locked.
    let body = serde_json::json!({ "token": f.token() }).to_string();
    let paired = send(
        f.addr,
        &request(
            "POST",
            "/api/pair",
            &[
                ("Host", "desk.vpn.example"),
                ("Origin", "https://desk.vpn.example"),
                ("Content-Type", "application/json"),
            ],
            &body,
        ),
    )
    .await;
    assert_eq!(paired.status, 200);
    let cookie = paired.header("set-cookie").unwrap();
    assert!(cookie.starts_with("__Host-agentloft_session="), "{cookie}");
    assert!(cookie.contains("Secure"));
    f.daemon.shutdown().await;
}

#[tokio::test]
async fn the_websocket_needs_a_session() {
    let f = start().await;
    let origin = f.origin();
    assert_eq!(f.ws(&[("Origin", &origin)]).await.err(), Some(401));
    assert_eq!(
        f.ws(&[
            ("Origin", &origin),
            ("Cookie", "agentloft_session=not-a-session")
        ])
        .await
        .err(),
        Some(401)
    );
    let token_as_cookie = format!("agentloft_session={}", f.token());
    assert_eq!(
        f.ws(&[("Origin", &origin), ("Cookie", &token_as_cookie)])
            .await
            .err(),
        Some(401)
    );
    assert_eq!(
        f.ws(&[("Origin", &origin), ("Authorization", "Bearer nope")])
            .await
            .err(),
        Some(401)
    );
    f.daemon.shutdown().await;
}

#[tokio::test]
async fn the_websocket_refuses_other_origins() {
    let f = start().await;
    let cookie = f.pair().await;
    let port = f.addr.port();
    for origin in [
        "https://evil.example".to_owned(),
        // Another port on this machine: a dev server, an agent's preview.
        "http://127.0.0.1:3000".to_owned(),
        format!("http://localhost:{port}"),
        format!("http://127.0.0.1:{port}.evil.example"),
        "null".to_owned(),
    ] {
        assert_eq!(
            f.ws(&[("Cookie", &cookie), ("Origin", &origin)])
                .await
                .err(),
            Some(403),
            "{origin}"
        );
    }
    // A cookie with no Origin at all isn't a browser we can vouch for.
    assert_eq!(f.ws(&[("Cookie", &cookie)]).await.err(), Some(403));
    // A browser that says another site is asking.
    assert_eq!(
        f.ws(&[
            ("Cookie", &cookie),
            ("Origin", &f.origin()),
            ("Sec-Fetch-Site", "cross-site")
        ])
        .await
        .err(),
        Some(403)
    );
    // A rebound host name, even with everything else right.
    assert_eq!(
        f.ws(&[
            ("Cookie", &cookie),
            ("Host", "evil.example"),
            ("Origin", "http://evil.example")
        ])
        .await
        .err(),
        Some(403)
    );
    // Our own page.
    assert!(
        f.ws(&[("Cookie", &cookie), ("Origin", &f.origin())])
            .await
            .is_ok()
    );
    f.daemon.shutdown().await;
}

#[tokio::test]
async fn cross_site_pairing_is_refused() {
    let f = start().await;
    let body = serde_json::json!({ "token": f.token() }).to_string();
    let host = f.host();
    let post = |headers: Vec<(&'static str, &'static str)>, body: String| {
        let host = host.clone();
        async move {
            let mut all = vec![("Host", host.as_str())];
            all.extend(headers);
            send(f.addr, &request("POST", "/api/pair", &all, &body)).await
        }
    };
    // From another origin, with the right token.
    let cross = post(
        vec![
            ("Origin", "https://evil.example"),
            ("Content-Type", "application/json"),
        ],
        body.clone(),
    )
    .await;
    assert_eq!(cross.status, 403);
    // A form post (the one cross-site POST that needs no preflight).
    let form = post(
        vec![("Content-Type", "application/x-www-form-urlencoded")],
        format!("token={}", f.token()),
    )
    .await;
    assert_eq!(form.status, 415);
    let plain = post(vec![("Content-Type", "text/plain")], body.clone()).await;
    assert_eq!(plain.status, 415);
    assert!(f.daemon.web.status().sessions.is_empty());
    f.daemon.shutdown().await;
}

#[tokio::test]
async fn responses_are_hardened_and_never_cors() {
    let f = start().await;
    let cookie = f.pair().await;
    for (path, headers) in [
        ("/", vec![]),
        ("/nope", vec![]),
        ("/api/session", vec![("Cookie", cookie.as_str())]),
        ("/loft_web.js", vec![("Cookie", cookie.as_str())]),
        ("/api/session", vec![("Origin", "https://evil.example")]),
    ] {
        let reply = f.get(path, &headers).await;
        let csp = reply.header("content-security-policy").unwrap();
        for part in [
            "default-src 'none'",
            "script-src 'self' 'wasm-unsafe-eval'",
            "frame-ancestors 'none'",
            "base-uri 'none'",
            "form-action 'none'",
        ] {
            assert!(csp.contains(part), "{path}: {part} in {csp}");
        }
        // No inline or evaluated script, ever; inline styles only as
        // attributes (GPUI's canvas), never as style sheets.
        for directive in csp.split(';').map(str::trim) {
            let relaxed =
                directive.contains("'unsafe-inline'") || directive.contains("'unsafe-eval'");
            assert!(
                !relaxed || directive.starts_with("style-src-attr "),
                "{directive}"
            );
        }
        assert!(csp.contains("style-src 'self';"));
        assert_eq!(reply.header("x-content-type-options"), Some("nosniff"));
        assert_eq!(reply.header("x-frame-options"), Some("DENY"));
        assert_eq!(reply.header("referrer-policy"), Some("no-referrer"));
        assert_eq!(
            reply.header("cross-origin-resource-policy"),
            Some("same-origin")
        );
        assert!(
            !reply
                .headers
                .iter()
                .any(|(k, _)| k.to_ascii_lowercase().starts_with("access-control-")),
            "{path}: {:?}",
            reply.headers
        );
        // Plain HTTP on loopback: no HSTS to poison other local servers.
        assert!(reply.header("strict-transport-security").is_none());
    }
    // A CORS preflight gets no permission.
    let preflight = send(
        f.addr,
        &request(
            "OPTIONS",
            "/api/pair",
            &[
                ("Host", &f.host()),
                ("Origin", "https://evil.example"),
                ("Access-Control-Request-Method", "POST"),
                ("Access-Control-Request-Headers", "content-type"),
            ],
            "",
        ),
    )
    .await;
    assert_eq!(preflight.status, 405);
    assert!(preflight.header("access-control-allow-origin").is_none());
    for method in ["PUT", "DELETE", "PATCH", "TRACE"] {
        let reply = send(f.addr, &request(method, "/", &[("Host", &f.host())], "")).await;
        assert_eq!(reply.status, 405, "{method}");
    }
    f.daemon.shutdown().await;
}

// ---------------------------------------------------------------------------
// Files
// ---------------------------------------------------------------------------

#[tokio::test]
async fn path_escapes_find_nothing() {
    let f = start().await;
    let cookie = f.pair().await;
    for path in [
        "/../secret.txt",
        "/..%2fsecret.txt",
        "/%2e%2e/secret.txt",
        "/%2e%2e%2fsecret.txt",
        "/..%5csecret.txt",
        "/./../secret.txt",
        "/boot.js/../../secret.txt",
        "//secret.txt",
        "/..;/secret.txt",
        "/index.html%00.txt",
        "/.env",
        "/etc/passwd",
    ] {
        let reply = f.get(path, &[("Cookie", &cookie)]).await;
        assert!(matches!(reply.status, 400 | 404), "{path}: {reply:?}");
        assert!(!reply.text().contains("hunter2"), "{path}");
    }
    #[cfg(unix)]
    {
        // A symlink planted in the bundle isn't followed.
        let secret = f.dir.path().join("secret.txt");
        std::os::unix::fs::symlink(&secret, f.dir.path().join("bundle/leak.txt")).unwrap();
        tokio::time::sleep(Duration::from_millis(2100)).await;
        let reply = f.get("/leak.txt", &[("Cookie", &cookie)]).await;
        assert_eq!(reply.status, 404);
    }
    f.daemon.shutdown().await;
}

#[tokio::test]
async fn assets_revalidate_and_compress() {
    let f = start().await;
    let cookie = f.pair().await;
    let wasm = f.get("/loft_web_bg.wasm", &[("Cookie", &cookie)]).await;
    assert_eq!(wasm.status, 200);
    assert_eq!(wasm.header("content-type"), Some("application/wasm"));
    assert_eq!(wasm.body, b"\0asm-plain");
    assert_eq!(wasm.header("cache-control"), Some("no-cache"));
    // What the page counts its progress against: the decoded size.
    assert_eq!(wasm.header("x-agentloft-size"), Some("10"));
    let etag = wasm.header("etag").unwrap().to_owned();

    let cached = f
        .get(
            "/loft_web_bg.wasm",
            &[("Cookie", &cookie), ("If-None-Match", &etag)],
        )
        .await;
    assert_eq!(cached.status, 304);
    assert!(cached.body.is_empty());

    // Brotli when the browser takes it (smaller), else gzip.
    for (accepted, coding, body) in [
        ("gzip, deflate, br, zstd", Some("br"), &b"brotlied"[..]),
        ("gzip", Some("gzip"), b"gzipped"),
        ("br;q=0, gzip", Some("gzip"), b"gzipped"),
        ("identity", None, b"\0asm-plain"),
    ] {
        let reply = f
            .get(
                "/loft_web_bg.wasm",
                &[("Cookie", &cookie), ("Accept-Encoding", accepted)],
            )
            .await;
        assert_eq!(reply.header("content-encoding"), coding, "{accepted}");
        assert_eq!(reply.body, body, "{accepted}");
        assert_eq!(reply.header("x-agentloft-size"), Some("10"));
    }
    // The compressed copy isn't a file of its own.
    for copy in ["/loft_web_bg.wasm.gz", "/loft_web_bg.wasm.br"] {
        assert_eq!(f.get(copy, &[("Cookie", &cookie)]).await.status, 404);
    }
    f.daemon.shutdown().await;
}

// ---------------------------------------------------------------------------
// Size and connection limits
// ---------------------------------------------------------------------------

#[tokio::test]
async fn oversized_requests_are_cut_off() {
    let f = start().await;
    // A pairing body far over its 4 KiB.
    let big = serde_json::json!({ "token": "x".repeat(64 * 1024) }).to_string();
    let reply = f.pair_with_body(&big).await;
    assert_eq!(reply.status, 413, "{reply:?}");
    // …which wasn't counted as a wrong guess.
    assert_eq!(f.pair_with(&f.token()).await.status, 200);

    // A request head over its 32 KiB.
    let huge = "a".repeat(64 * 1024);
    let reply = f.get("/", &[("X-Padding", &huge)]).await;
    assert!(matches!(reply.status, 400 | 431 | 0), "{}", reply.status);
    assert!(!reply.text().contains("doctype"));
    f.daemon.shutdown().await;
}

impl Fixture {
    async fn pair_with_body(&self, body: &str) -> Reply {
        send(
            self.addr,
            &request(
                "POST",
                "/api/pair",
                &[
                    ("Host", &self.host()),
                    ("Origin", &self.origin()),
                    ("Content-Type", "application/json"),
                ],
                body,
            ),
        )
        .await
    }
}

#[tokio::test]
async fn an_oversized_websocket_message_ends_the_connection() {
    let f = start().await;
    let (mut socket, _) = f.connected().await;
    // One byte over the protocol's frame limit.
    let big = "x".repeat(MAX_FRAME_LEN + 1);
    let _ = socket.0.send(Message::text(big)).await;
    let code = socket.closed().await;
    assert!(
        matches!(code, Some(1009) | None),
        "closed with {code:?} (1009 = message too big)"
    );
    // The daemon is fine: a new connection works.
    let (mut again, _) = f.connected().await;
    assert_eq!(again.request(1, Request::Ping).await, Ok(Response::Pong));
    f.daemon.shutdown().await;
}

#[tokio::test]
async fn connections_are_capped() {
    let f = start().await;
    // Hold every slot open with connections that say nothing.
    let mut held = Vec::new();
    for _ in 0..128 {
        held.push(TcpStream::connect(f.addr).await.unwrap());
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    // One more gets no answer.
    let stream = TcpStream::connect(f.addr).await.unwrap();
    let reply = exchange(stream, &request("GET", "/", &[("Host", &f.host())], "")).await;
    assert_eq!(reply.status, 0, "{reply:?}");
    // Slots come back when connections go.
    drop(held);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(f.get("/", &[]).await.status, 200);
    f.daemon.shutdown().await;
}

// ---------------------------------------------------------------------------
// The protocol over the WebSocket, and what a browser session may do
// ---------------------------------------------------------------------------

#[tokio::test]
async fn the_websocket_carries_the_protocol() {
    let f = start().await;
    let (mut socket, _) = f.connected().await;
    assert_eq!(socket.request(1, Request::Ping).await, Ok(Response::Pong));

    socket
        .send(&ClientMsg::Subscribe {
            sub_id: 7,
            topic: Topic::Workspace,
        })
        .await;
    match socket.recv().await {
        ServerMsg::Snapshot {
            sub_id: 7,
            snapshot: Snapshot::Workspace { .. },
        } => {}
        other => panic!("{other:?}"),
    }
    // Binary frames work too.
    let ping = serde_json::to_vec(&ClientMsg::Request {
        id: 2,
        body: Request::Ping,
    })
    .unwrap();
    socket.0.send(Message::binary(ping)).await.unwrap();
    loop {
        if let ServerMsg::Response { id: 2, result } = socket.recv().await {
            assert_eq!(result, Ok(Response::Pong));
            break;
        }
    }
    assert_eq!(f.daemon.web.status().sessions[0].connections, 1);
    f.daemon.shutdown().await;
}

#[tokio::test]
async fn a_browser_session_is_held_to_its_limits() {
    let f = start_with("allow_terminal = false").await;
    let (mut socket, _, access) = f.greeted().await;
    assert!(!access.terminal);
    let forbidden = |r: Result<Response, ErrorBody>| {
        matches!(&r, Err(e) if e.code == ErrorCode::Forbidden) || panic!("{r:?}")
    };
    // Can't stop the daemon, manage web access, or see the pairing link.
    forbidden(
        socket
            .request(
                1,
                Request::Shutdown {
                    reason: ShutdownReason::User,
                },
            )
            .await,
    );
    forbidden(socket.request(2, Request::WebStatus).await);
    forbidden(socket.request(3, Request::WebRotateToken).await);
    // Can't point the daemon at arbitrary folders or files.
    forbidden(
        socket
            .request(
                4,
                Request::AddProject {
                    path: "/".into(),
                    name: None,
                },
            )
            .await,
    );
    let secret = f.dir.path().join("secret.txt");
    let read = socket
        .request(
            5,
            Request::ReadPath {
                path: secret.to_string_lossy().into_owned(),
                thread_id: None,
                offset: 0,
            },
        )
        .await;
    assert!(read.is_err(), "{read:?}");
    // Can't change what agents run.
    forbidden(
        socket
            .request(
                6,
                Request::ChangeSetting {
                    key: "harness.claude.path".into(),
                    value: serde_json::json!("/tmp/evil"),
                    from: None,
                },
            )
            .await,
    );
    // No terminal once the config says so: not its requests, not its output.
    forbidden(
        socket
            .request(
                7,
                Request::ListTerminals {
                    key_prefix: String::new(),
                },
            )
            .await,
    );
    socket
        .send(&ClientMsg::Subscribe {
            sub_id: 9,
            topic: Topic::Terminal(TerminalId::new()),
        })
        .await;
    assert!(matches!(socket.recv().await, ServerMsg::Fatal(e) if e.code == ErrorCode::Forbidden));
    // The daemon is still up, and ordinary work goes through.
    assert_eq!(socket.request(10, Request::Ping).await, Ok(Response::Pong));
    assert!(f.daemon.web.status().running);
    f.daemon.shutdown().await;
}

#[tokio::test]
async fn terminals_follow_who_can_reach_the_listener() {
    // Only this machine can reach it: a browser gets a shell, and is told.
    let f = start().await;
    let (mut socket, _, access) = f.greeted().await;
    assert!(access.terminal);
    let list = Request::ListTerminals {
        key_prefix: String::new(),
    };
    assert!(
        matches!(
            socket.request(1, list.clone()).await,
            Ok(Response::Terminals { .. })
        ),
        "terminal requests go through"
    );
    f.daemon.shutdown().await;

    // A proxy's or tunnel's name in front of it: not unless asked for.
    let f = start_with("allowed_hosts = [\"desk.example\"]").await;
    let (mut socket, _, access) = f.greeted().await;
    assert!(!access.terminal);
    let refused = socket.request(1, list.clone()).await;
    assert!(
        matches!(&refused, Err(e) if e.code == ErrorCode::Forbidden),
        "{refused:?}"
    );
    f.daemon.shutdown().await;

    // Asked for, it is given there too.
    let f = start_with("allowed_hosts = [\"desk.example\"]\nallow_terminal = true").await;
    let (_, _, access) = f.greeted().await;
    assert!(access.terminal);
    f.daemon.shutdown().await;
}

#[tokio::test]
async fn the_daemons_browser_follows_who_can_reach_the_listener() {
    // Asking about a page that isn't open starts no browser: "not found"
    // means the request got past the gate, "forbidden" that it didn't.
    let ask = || Request::PageSelection { id: PageId::new() };
    let code = |r: Result<Response, ErrorBody>| r.unwrap_err().code;

    // Only this machine can reach it: allowed, and the session is told.
    let f = start().await;
    let (mut socket, _, access) = f.greeted().await;
    assert!(access.browser);
    assert_eq!(code(socket.request(1, ask()).await), ErrorCode::NotFound);
    f.daemon.shutdown().await;

    // Turned off: refused, pictures included.
    let f = start_with("allow_browser = false").await;
    let (mut socket, _, access) = f.greeted().await;
    assert!(!access.browser && access.terminal);
    assert_eq!(code(socket.request(1, ask()).await), ErrorCode::Forbidden);
    socket
        .send(&ClientMsg::Subscribe {
            sub_id: 9,
            topic: Topic::Page(PageId::new()),
        })
        .await;
    assert!(matches!(socket.recv().await, ServerMsg::Fatal(e) if e.code == ErrorCode::Forbidden));
    f.daemon.shutdown().await;

    // A proxy's or tunnel's name in front of it: not unless asked for.
    let f = start_with("allowed_hosts = [\"desk.example\"]").await;
    let (mut socket, _, access) = f.greeted().await;
    assert!(!access.browser);
    assert_eq!(code(socket.request(1, ask()).await), ErrorCode::Forbidden);
    f.daemon.shutdown().await;
}

#[tokio::test]
async fn a_page_that_is_not_open_says_so_to_its_viewer() {
    let f = start().await;
    let (mut socket, _) = f.connected().await;
    let id = PageId::new();
    socket
        .send(&ClientMsg::Subscribe {
            sub_id: 4,
            topic: Topic::Page(id.clone()),
        })
        .await;
    // Not an error for the whole connection: just this page, closed.
    match socket.recv().await {
        ServerMsg::PageClosed {
            sub_id, id: got, ..
        } => assert_eq!((sub_id, got), (4, id)),
        other => panic!("{other:?}"),
    }
    assert_eq!(socket.request(1, Request::Ping).await, Ok(Response::Pong));
    // An acknowledgement for nothing is ignored.
    socket
        .send(&ClientMsg::PageFrameAck { sub_id: 4, seq: 7 })
        .await;
    assert_eq!(socket.request(2, Request::Ping).await, Ok(Response::Pong));
    f.daemon.shutdown().await;
}

#[tokio::test]
async fn only_local_clients_manage_web_access() {
    let f = start().await;
    let local = f.local().await;
    let Response::WebStatus { status } = local.request(Request::WebStatus).await.unwrap() else {
        panic!()
    };
    assert!(status.running);
    let link = status.pairing_url.unwrap();
    // The token rides in the fragment, never the query.
    assert!(link.contains("/#token="), "{link}");
    assert!(!link.contains('?'));
    // A local client isn't a remote session.
    assert!(local.welcome().remote.is_none());
    f.daemon.shutdown().await;
}

// ---------------------------------------------------------------------------
// Revocation and rotation
// ---------------------------------------------------------------------------

#[tokio::test]
async fn revoking_a_session_closes_its_connection_at_once() {
    let f = start().await;
    let (mut socket, cookie) = f.connected().await;
    let local = f.local().await;
    let Response::WebStatus { status } = local.request(Request::WebStatus).await.unwrap() else {
        panic!()
    };
    assert_eq!(status.sessions.len(), 1);
    let ours = status.sessions[0].id.clone();
    let (mut other, other_cookie) = f.connected().await;
    assert_eq!(f.daemon.web.status().sessions.len(), 2);

    let started = std::time::Instant::now();
    let Response::WebStatus { status } = local
        .request(Request::WebRevokeSession { id: ours })
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(status.sessions.len(), 1);
    assert_eq!(socket.closed().await, Some(4401));
    assert!(started.elapsed() < Duration::from_secs(1));
    // Its cookie is dead for new requests and reconnects.
    assert_eq!(
        f.get("/api/session", &[("Cookie", &cookie)]).await.status,
        401
    );
    assert_eq!(
        f.ws(&[("Cookie", &cookie), ("Origin", &f.origin())])
            .await
            .err(),
        Some(401)
    );
    // The other browser is untouched…
    assert_eq!(other.request(1, Request::Ping).await, Ok(Response::Pong));
    // …until everyone is signed out.
    local.request(Request::WebRevokeAllSessions).await.unwrap();
    assert_eq!(other.closed().await, Some(4401));
    assert_eq!(
        f.get("/api/session", &[("Cookie", &other_cookie)])
            .await
            .status,
        401
    );
    f.daemon.shutdown().await;
}

#[tokio::test]
async fn rotating_the_token_ends_the_old_link_and_every_session() {
    let f = start().await;
    let old = f.token();
    let (mut socket, cookie) = f.connected().await;
    let local = f.local().await;
    let Response::WebStatus { status } = local.request(Request::WebRotateToken).await.unwrap()
    else {
        panic!()
    };
    assert!(status.sessions.is_empty());
    let new = f.token();
    assert_ne!(old, new);
    assert_eq!(socket.closed().await, Some(4401));
    assert_eq!(
        f.get("/api/session", &[("Cookie", &cookie)]).await.status,
        401
    );
    assert_eq!(f.pair_with(&old).await.status, 401);
    assert_eq!(f.pair_with(&new).await.status, 200);
    f.daemon.shutdown().await;
}

#[tokio::test]
async fn turning_web_access_off_drops_connections() {
    let f = start().await;
    let (mut socket, _) = f.connected().await;
    std::fs::write(f.paths.config_file(), "[web]\nenabled = false\n").unwrap();
    f.local()
        .await
        .request(Request::ReloadConfig)
        .await
        .unwrap();
    // 1001 = going away: the page should retry, not ask to pair again.
    let code = socket.closed().await;
    assert!(matches!(code, Some(1001) | None), "{code:?}");
    assert_eq!(u16::from(CloseCode::Away), 1001);
    f.daemon.shutdown().await;
}

#[tokio::test]
async fn sessions_survive_a_daemon_restart() {
    let f = start().await;
    let cookie = f.pair().await;
    let Fixture {
        daemon, paths, dir, ..
    } = f;
    daemon.shutdown().await;

    let daemon = Daemon::start(DaemonOptions {
        paths: paths.clone(),
        harnesses: vec![],
        capture_login_env: false,
        check_agent_updates: false,
        mcp_bridge: None,
        web_bundle: Some(dir.path().join("bundle")),
        device_backends: Some(Vec::new()),
    })
    .await
    .unwrap();
    let f = Fixture {
        addr: daemon.web.local_addr().unwrap(),
        daemon,
        paths,
        dir,
    };
    assert_eq!(
        f.get("/api/session", &[("Cookie", &cookie)]).await.status,
        200
    );
    f.daemon.shutdown().await;
}

// ---------------------------------------------------------------------------
// Non-browser clients and TLS
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_native_client_can_pair_for_a_bearer_session() {
    let f = start().await;
    let body = serde_json::json!({ "token": f.token(), "bearer": true }).to_string();
    // No Origin: not a browser.
    let reply = send(
        f.addr,
        &request(
            "POST",
            "/api/pair",
            &[("Host", &f.host()), ("Content-Type", "application/json")],
            &body,
        ),
    )
    .await;
    assert_eq!(reply.status, 200);
    assert!(reply.header("set-cookie").is_none());
    let session = reply.json()["session"].as_str().unwrap().to_owned();
    let bearer = format!("Bearer {session}");
    // A bearer session needs no Origin (nothing sends it automatically)…
    assert!(f.ws(&[("Authorization", &bearer)]).await.is_ok());
    // …but a wrong one is still refused.
    assert_eq!(
        f.ws(&[
            ("Authorization", &bearer),
            ("Origin", "https://evil.example")
        ])
        .await
        .err(),
        Some(403)
    );
    f.daemon.shutdown().await;
}

#[tokio::test]
async fn tls_serves_https_with_secure_cookies() {
    use tokio_rustls::rustls;
    let certs = tempfile::tempdir().unwrap();
    let generated =
        rcgen::generate_simple_self_signed(vec!["localhost".to_owned(), "127.0.0.1".to_owned()])
            .unwrap();
    let cert_file = certs.path().join("cert.pem");
    let key_file = certs.path().join("key.pem");
    std::fs::write(&cert_file, generated.cert.pem()).unwrap();
    std::fs::write(&key_file, generated.signing_key.serialize_pem()).unwrap();
    // In single quotes, TOML takes a Windows path's backslashes as they are.
    let f = start_with(&format!(
        "tls_cert = '{}'\ntls_key = '{}'",
        cert_file.display(),
        key_file.display()
    ))
    .await;
    let status = f.daemon.web.status();
    assert!(status.running && status.tls, "{status:?}");
    assert!(status.url.as_deref().unwrap().starts_with("https://"));

    let mut roots = rustls::RootCertStore::empty();
    roots.add(generated.cert.der().clone()).unwrap();
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_root_certificates(roots)
    .with_no_client_auth();
    let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
    let tls = |raw: Vec<u8>| {
        let connector = connector.clone();
        async move {
            let tcp = TcpStream::connect(f.addr).await.unwrap();
            let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
            let stream = connector.connect(name, tcp).await.unwrap();
            exchange(stream, &raw).await
        }
    };

    let host = format!("localhost:{}", f.addr.port());
    let page = tls(request("GET", "/", &[("Host", &host)], "")).await;
    assert_eq!(page.status, 200);
    assert!(
        page.header("strict-transport-security")
            .unwrap()
            .contains("max-age=")
    );

    let body = serde_json::json!({ "token": f.token() }).to_string();
    let origin = format!("https://{host}");
    let paired = tls(request(
        "POST",
        "/api/pair",
        &[
            ("Host", &host),
            ("Origin", &origin),
            ("Content-Type", "application/json"),
        ],
        &body,
    ))
    .await;
    assert_eq!(paired.status, 200);
    let cookie = paired.header("set-cookie").unwrap();
    assert!(cookie.starts_with("__Host-agentloft_session="), "{cookie}");
    assert!(cookie.contains("Secure") && cookie.contains("HttpOnly"));

    // Plain HTTP to the TLS port gets nothing.
    let plain = send(f.addr, &request("GET", "/", &[("Host", &host)], "")).await;
    assert_eq!(plain.status, 0, "{plain:?}");
    f.daemon.shutdown().await;
}

// ---------------------------------------------------------------------------
// Videos: files streamed to the page
// ---------------------------------------------------------------------------

#[tokio::test]
async fn videos_stream_in_ranges_from_work_folders_only() {
    let f = start().await;
    // A project with a "video" in it, added as the desktop app would.
    let project = f.dir.path().join("reels");
    std::fs::create_dir_all(&project).unwrap();
    let video: Vec<u8> = (0..=255u8).cycle().take(1000).collect();
    std::fs::write(project.join("my reel.mp4"), &video).unwrap();
    let (local, _events) = Client::connect(&f.paths.socket_file(), ClientKind::Cli, "test")
        .await
        .unwrap();
    local
        .request(Request::AddProject {
            path: project.to_string_lossy().into_owned(),
            name: None,
        })
        .await
        .unwrap();

    let cookie = f.pair().await;
    let url = |path: &std::path::Path| {
        let encoded: String = path
            .to_string_lossy()
            .bytes()
            .map(|b| match b {
                b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'.' | b'-' | b'_' => {
                    (b as char).to_string()
                }
                _ => format!("%{b:02X}"),
            })
            .collect();
        format!("/api/file?path={encoded}")
    };
    let reel = url(&project.join("my reel.mp4"));

    // Whole, typed for a <video>, saying it can seek.
    let whole = f.get(&reel, &[("Cookie", &cookie)]).await;
    assert_eq!(whole.status, 200, "{whole:?}");
    assert_eq!(whole.body, video);
    assert_eq!(whole.header("content-type"), Some("video/mp4"));
    assert_eq!(whole.header("accept-ranges"), Some("bytes"));
    // A range, as a <video> asks when it seeks.
    let part = f
        .get(&reel, &[("Cookie", &cookie), ("Range", "bytes=100-199")])
        .await;
    assert_eq!(part.status, 206);
    assert_eq!(part.header("content-range"), Some("bytes 100-199/1000"));
    assert_eq!(part.body, &video[100..200]);
    let past = f
        .get(&reel, &[("Cookie", &cookie), ("Range", "bytes=5000-")])
        .await;
    assert_eq!(past.status, 416);

    // Not signed in; another site asking; a file outside the work folders.
    assert_eq!(f.get(&reel, &[]).await.status, 401);
    let cross = f
        .get(
            &reel,
            &[("Cookie", &cookie), ("Sec-Fetch-Site", "cross-site")],
        )
        .await;
    assert_eq!(cross.status, 403);
    let secret = f.dir.path().join("secret.txt");
    std::fs::write(&secret, "hunter2").unwrap();
    let outside = f.get(&url(&secret), &[("Cookie", &cookie)]).await;
    assert_eq!(outside.status, 404);
    assert!(!String::from_utf8_lossy(&outside.body).contains("hunter2"));
    // The page may play it: media from this origin is allowed.
    let csp = whole.header("content-security-policy").unwrap_or_default();
    assert!(csp.contains("media-src 'self'"), "{csp}");
}

// ---------------------------------------------------------------------------
// Public with Cloudflare Tunnel, and the website (ADR-0019)
// ---------------------------------------------------------------------------

/// Wait until `check` holds for the daemon's web status.
async fn until(fx: &Fixture, what: &str, check: impl Fn(&WebStatus) -> bool) -> WebStatus {
    for _ in 0..200 {
        let status = fx.daemon.web.status();
        if check(&status) {
            return status;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out waiting for {what}: {:?}", fx.daemon.web.status());
}

const SECRET: &str = "kkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkk";

/// What linking leaves in the home, as the website's answer would.
fn linked(paths: &Paths) {
    let dir = paths.web_dir();
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("website.json"),
        serde_json::json!({
            "website": "https://site.example",
            "machine_id": "m_1",
            "secret": SECRET,
            "user_id": "g_2",
            "email": "a@example.com",
            "linked_ms": 0,
        })
        .to_string(),
    )
    .unwrap();
}

/// A ticket as the website makes one (`cloud/src/crypto.js`).
fn ticket(secret: &str, aud: &str, patch: serde_json::Value) -> String {
    use base64::Engine as _;
    use hmac::Mac as _;
    let b64 = |b: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let mut claims = serde_json::json!({
        "v": 1, "m": "m_1", "u": "g_2", "e": "a@example.com", "aud": aud,
        "iat": now, "exp": now + 120,
        "n": format!("n{}", rand_nonce()),
    });
    for (k, v) in patch.as_object().unwrap() {
        claims[k] = v.clone();
    }
    let payload = b64(claims.to_string().as_bytes());
    let mut mac = hmac::Hmac::<sha2::Sha256>::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(payload.as_bytes());
    format!("{payload}.{}", b64(&mac.finalize().into_bytes()))
}

fn rand_nonce() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

impl Fixture {
    async fn post_ticket(&self, ticket: &str, origin: Option<&str>) -> Reply {
        let body = serde_json::json!({ "ticket": ticket }).to_string();
        let host = self.host();
        let mut headers = vec![
            ("Host", host.as_str()),
            ("Content-Type", "application/json"),
        ];
        if let Some(origin) = origin {
            headers.push(("Origin", origin));
        }
        send(self.addr, &request("POST", "/api/ticket", &headers, &body)).await
    }
}

#[tokio::test]
async fn a_ticket_from_the_website_signs_a_browser_in_once() {
    let fx = start_seeded("", linked).await;
    let origin = fx.origin();
    let good = ticket(SECRET, &origin, serde_json::json!({}));

    let reply = fx.post_ticket(&good, Some(&origin)).await;
    assert_eq!(reply.status, 200, "{reply:?}");
    let cookie = reply
        .header("set-cookie")
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let session = fx.get("/api/session", &[("Cookie", &cookie)]).await;
    assert_eq!(session.status, 200);
    let sessions = fx.daemon.web.status().sessions;
    assert!(sessions[0].label.contains("a@example.com"), "{sessions:?}");

    // Once only.
    assert_eq!(fx.post_ticket(&good, Some(&origin)).await.status, 401);
    // Only for the origin it names, from a page that says where it is.
    let elsewhere = ticket(SECRET, "https://other.example", serde_json::json!({}));
    assert_eq!(fx.post_ticket(&elsewhere, Some(&origin)).await.status, 401);
    let fresh = ticket(SECRET, &origin, serde_json::json!({}));
    assert_eq!(fx.post_ticket(&fresh, None).await.status, 403);
    assert_eq!(
        fx.post_ticket(&fresh, Some("http://evil.example"))
            .await
            .status,
        403
    );
    // Signed with another key, for another account, or stale.
    for bad in [
        ticket(
            "another-key-another-key-another-key-another",
            &origin,
            serde_json::json!({}),
        ),
        ticket(SECRET, &origin, serde_json::json!({ "u": "g_9" })),
        ticket(SECRET, &origin, serde_json::json!({ "iat": 1, "exp": 100 })),
    ] {
        assert_eq!(fx.post_ticket(&bad, Some(&origin)).await.status, 401);
    }
    // Wrong tickets count like wrong tokens: the address is locked out.
    let locked = fx.post_ticket(&fresh, Some(&origin)).await;
    assert_eq!(locked.status, 429, "{locked:?}");
}

#[tokio::test]
async fn a_ticket_needs_a_linked_computer() {
    let fx = start().await;
    let origin = fx.origin();
    let reply = fx
        .post_ticket(
            &ticket(SECRET, &origin, serde_json::json!({})),
            Some(&origin),
        )
        .await;
    assert_eq!(reply.status, 401);
    assert_eq!(reply.json()["error"], "not_linked");
}

/// A stand-in for the website: answers linking, collects reports.
struct FakeSite {
    addr: SocketAddr,
    seen: Arc<std::sync::Mutex<Vec<(String, String, String)>>>,
    /// Answer reports with 401 (removed on the website).
    removed: Arc<std::sync::atomic::AtomicBool>,
}

impl FakeSite {
    async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let removed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (log, gone) = (seen.clone(), removed.clone());
        tokio::spawn(async move {
            let polls = Arc::new(std::sync::atomic::AtomicU32::new(0));
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let (log, gone, polls) = (log.clone(), gone.clone(), polls.clone());
                tokio::spawn(async move {
                    let mut bytes = Vec::new();
                    let mut buf = [0u8; 4096];
                    // Head, then as much body as it says.
                    loop {
                        let n = stream.read(&mut buf).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        bytes.extend_from_slice(&buf[..n]);
                        let text = String::from_utf8_lossy(&bytes).to_string();
                        if let Some(end) = text.find("\r\n\r\n") {
                            let len = text[..end]
                                .lines()
                                .find_map(|l| {
                                    l.to_ascii_lowercase()
                                        .strip_prefix("content-length:")
                                        .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                                })
                                .unwrap_or(0);
                            if bytes.len() >= end + 4 + len {
                                break;
                            }
                        }
                    }
                    let text = String::from_utf8_lossy(&bytes).to_string();
                    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
                    let path = head.split(' ').nth(1).unwrap_or("").to_owned();
                    let bearer = head
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .starts_with("authorization:")
                                .then(|| l.split_once(':').unwrap().1.trim().to_owned())
                        })
                        .unwrap_or_default();
                    log.lock()
                        .unwrap()
                        .push((path.clone(), bearer, body.to_owned()));
                    let (status, json) = match path.as_str() {
                        "/api/link/start" => (
                            200,
                            serde_json::json!({
                                "device_code": "dev1", "user_code": "BCDF-GH23",
                                "verify_url": format!("http://{addr}/link#k=key1"),
                                "interval": 1, "expires_in": 60,
                            }),
                        ),
                        "/api/link/poll" => {
                            if polls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                                (202, serde_json::json!({ "pending": true }))
                            } else {
                                (
                                    200,
                                    serde_json::json!({
                                        "machine_id": "m_1", "secret": SECRET,
                                        "user_id": "g_2", "email": "a@example.com",
                                    }),
                                )
                            }
                        }
                        "/api/machine/report" if gone.load(std::sync::atomic::Ordering::SeqCst) => {
                            (401, serde_json::json!({ "error": "unlinked" }))
                        }
                        "/api/machine/report" => (
                            200,
                            serde_json::json!({ "ok": true, "email": "a@example.com" }),
                        ),
                        "/api/machine/unlink" => (200, serde_json::json!({ "ok": true })),
                        _ => (404, serde_json::json!({ "error": "not_found" })),
                    };
                    let body = json.to_string();
                    let reply = format!(
                        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(reply.as_bytes()).await;
                });
            }
        });
        Self {
            addr,
            seen,
            removed,
        }
    }

    fn calls(&self, path: &str) -> Vec<(String, String)> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|(p, _, _)| p == path)
            .map(|(_, bearer, body)| (bearer.clone(), body.clone()))
            .collect()
    }

    async fn until_called(&self, path: &str) -> Vec<(String, String)> {
        for _ in 0..200 {
            let calls = self.calls(path);
            if !calls.is_empty() {
                return calls;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("{path} was never called: {:?}", self.seen.lock().unwrap());
    }
}

#[tokio::test]
async fn linking_to_the_website_reporting_and_unlinking() {
    let site = FakeSite::start().await;
    // Linking turns the quick tunnel on: a cloudflared that isn't there,
    // so nothing reaches Cloudflare or downloads one.
    let mut fx = start_with(&format!(
        "website = \"http://{}\"\ncloudflared_cli = \"/nonexistent/cloudflared\"",
        site.addr
    ))
    .await;
    let local = fx.local().await;

    let Response::WebStatus { status } = local.request(Request::WebLinkStart).await.unwrap() else {
        panic!()
    };
    let pending = status.website.pending.expect("waiting for approval");
    assert_eq!(pending.user_code, "BCDF-GH23");
    assert!(
        pending
            .verify_url
            .starts_with(&format!("http://{}/link", site.addr))
    );
    let start = site.calls("/api/link/start");
    let asked: serde_json::Value = serde_json::from_str(&start[0].1).unwrap();
    assert!(asked["name"].as_str().is_some_and(|n| !n.is_empty()));

    // Approved on the website: the daemon collects its key and reports.
    let status = until(&fx, "the link", |s| s.website.account.is_some()).await;
    assert_eq!(status.website.account.as_deref(), Some("a@example.com"));
    assert!(status.website.pending.is_none());
    let reports = site.until_called("/api/machine/report").await;
    assert_eq!(reports[0].0, format!("Bearer m_1.{SECRET}"));
    let report: serde_json::Value = serde_json::from_str(&reports[0].1).unwrap();
    assert!(
        report["url"].is_null(),
        "no address to give while local only"
    );
    assert_eq!(report["public"], false);
    // The name is the one linked with; only its owner renames it there.
    assert!(report.get("name").is_none(), "{report}");
    let saved = fx.paths.web_dir().join("website.json");
    assert!(saved.exists());

    // Linked, so public through a quick tunnel, with nothing else to do.
    let status = until(&fx, "the tunnel asked for", |s| s.tunnel.is_some()).await;
    let config = std::fs::read_to_string(fx.paths.config_file()).unwrap();
    assert!(config.contains("tunnel = \"quick\""), "{config}");
    assert_eq!(status.tunnel.unwrap().state, "missing");
    // The listener started again for the new config (`port = 0` here: on
    // another port).
    fx.addr = fx.daemon.web.local_addr().unwrap();

    // The key it got is the one tickets are checked with.
    let origin = fx.origin();
    let reply = fx
        .post_ticket(
            &ticket(SECRET, &origin, serde_json::json!({})),
            Some(&origin),
        )
        .await;
    assert_eq!(reply.status, 200, "{reply:?}");

    // Removed on the website: the next report finds out and unlinks here.
    site.removed
        .store(true, std::sync::atomic::Ordering::SeqCst);
    local.request(Request::WebSync).await.unwrap();
    let status = until(&fx, "the unlink", |s| s.website.account.is_none()).await;
    assert!(status.website.error.unwrap().contains("removed"));
    assert!(!saved.exists());
    assert_eq!(
        fx.post_ticket(
            &ticket(SECRET, &origin, serde_json::json!({})),
            Some(&origin)
        )
        .await
        .status,
        401
    );
}

#[tokio::test]
async fn unlinking_tells_the_website() {
    let site = FakeSite::start().await;
    let fx = start_seeded(&format!("website = \"http://{}\"", site.addr), |paths| {
        linked(paths);
        // Linked to that site.
        let file = paths.web_dir().join("website.json");
        let mut json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        json["website"] = format!("http://{}", site.addr).into();
        std::fs::write(&file, json.to_string()).unwrap();
    })
    .await;
    let local = fx.local().await;
    local.request(Request::WebUnlink).await.unwrap();
    let calls = site.until_called("/api/machine/unlink").await;
    assert_eq!(calls[0].0, format!("Bearer m_1.{SECRET}"));
    assert!(fx.daemon.web.status().website.account.is_none());
    assert!(!fx.paths.web_dir().join("website.json").exists());
}

const TUNNEL: &str = "agentloft-desk.example.com";
const TUNNEL_ID: &str = "6ff42ae2-765d-4adf-8112-31c55c1551ef";

/// A stand-in `cloudflared` in `dir`: `tunnel create` writes credentials
/// where it is told and prints the new tunnel; `route dns` adds the
/// record; `tunnel run` says it connected, notes its pid in `run.pid`, and
/// waits. Every call is logged in `calls.log`.
#[cfg(unix)] // a shell script
fn fake_cloudflared(dir: &std::path::Path) -> std::path::PathBuf {
    let script = r#"#!/bin/sh
DIR='@DIR@'
echo "$@" >> "$DIR/calls.log"
cred=""; prev=""
for a in "$@"; do
  if [ "$prev" = "--credentials-file" ] || [ "$prev" = "--cred-file" ]; then cred="$a"; fi
  prev="$a"
done
case " $* " in
  *" create "*)
    [ -f "$DIR/exists" ] && { echo "failed to create tunnel: Create Tunnel API call failed: tunnel with name already exists" >&2; exit 1; }
    [ -e "$cred" ] && { echo "credentials file already exists" >&2; exit 1; }
    printf '{"AccountTag":"acct","TunnelSecret":"c2VjcmV0","TunnelID":"@ID@"}' > "$cred"
    chmod 400 "$cred"
    printf '{\n  "id": "@ID@",\n  "name": "x"\n}\n'
    echo "WRN Your version 2026.10.3 is outdated" >&2
    exit 0 ;;
  *" list "*)
    printf '[{"id":"@ID@","name":"x"}]\n'
    echo "WRN Your version 2026.10.3 is outdated" >&2
    exit 0 ;;
  *" token "*)
    [ -e "$cred" ] && { echo "permission denied" >&2; exit 1; }
    printf '{"AccountTag":"acct","TunnelSecret":"c2VjcmV0","TunnelID":"@ID@"}' > "$cred"
    chmod 400 "$cred"
    exit 0 ;;
  *" route dns "*)
    echo "INF Added CNAME @HOST@ which will route to this tunnel tunnelID=@ID@"
    exit 0 ;;
  *" run "*)
    echo $$ > "$DIR/run.pid"
    echo "2026-11-15T00:00:00Z INF Registered tunnel connection connIndex=0" >&2
    exec sleep 600 ;;
esac
echo "unknown command" >&2
exit 1
"#
    .replace("@DIR@", &dir.display().to_string())
    .replace("@HOST@", TUNNEL)
    .replace("@ID@", TUNNEL_ID);
    let bin = dir.join("cloudflared");
    std::fs::write(&bin, script).unwrap();
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

/// A request to the public name, as `cloudflared` passes it on: from
/// loopback, with the browser's address in `CF-Connecting-IP` (Cloudflare's
/// edge sets it; a browser can't).
async fn via_tunnel(
    fx: &Fixture,
    method: &str,
    path: &str,
    client: &str,
    extra: &[(&str, &str)],
    body: &str,
) -> Reply {
    let origin = format!("https://{TUNNEL}");
    let mut headers = vec![
        ("Host", TUNNEL),
        ("Origin", origin.as_str()),
        ("CF-Connecting-IP", client),
        ("X-Forwarded-For", "203.0.113.250"),
    ];
    headers.extend_from_slice(extra);
    send(fx.addr, &request(method, path, &headers, body)).await
}

fn alive(pid: &str) -> bool {
    std::process::Command::new("kill")
        .args(["-0", pid.trim()])
        .status()
        .is_ok_and(|s| s.success())
}

/// Public with Cloudflare Tunnel: set up once, run and watched by the
/// daemon. On the public name only a ticket from the website signs a
/// browser in; the linked website, and only it, may frame it; turning it
/// off stops `cloudflared` and the name is refused.
#[cfg(unix)] // fake_cloudflared
#[tokio::test]
async fn the_tunnel_takes_only_tickets_from_the_website() {
    let site = FakeSite::start().await;
    let cf = tempfile::tempdir().unwrap();
    let cli = fake_cloudflared(cf.path());
    let fx = start_seeded(
        &format!(
            "tunnel = \"{TUNNEL}\"\ncloudflared_cli = \"{}\"\nwebsite = \"http://{}\"",
            cli.display(),
            site.addr
        ),
        |paths| {
            linked(paths);
            let file = paths.web_dir().join("website.json");
            let mut json: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
            json["website"] = format!("http://{}", site.addr).into();
            std::fs::write(&file, json.to_string()).unwrap();
        },
    )
    .await;
    let status = until(&fx, "the tunnel", |s| {
        s.tunnel.as_ref().is_some_and(|t| t.state == "on")
    })
    .await;
    assert_eq!(
        status.tunnel.as_ref().unwrap().url,
        Some(format!("https://{TUNNEL}"))
    );

    // Set up once: the tunnel, its credentials (private), its DNS record;
    // then run, forwarding to the listener.
    let calls = std::fs::read_to_string(cf.path().join("calls.log")).unwrap();
    assert!(
        calls.contains("tunnel create --output json --credentials-file"),
        "{calls}"
    );
    assert!(
        calls.contains(&format!("tunnel route dns {TUNNEL_ID} {TUNNEL}")),
        "{calls}"
    );
    assert!(
        calls.contains(&format!(
            "--url http://127.0.0.1:{} {TUNNEL_ID}",
            fx.addr.port()
        )),
        "{calls}"
    );
    use std::os::unix::fs::PermissionsExt as _;
    let mode = std::fs::metadata(fx.paths.web_dir().join("cloudflare-tunnel.json"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
    // Listed, but the pairing link never points at the public address.
    let public: Vec<_> = status
        .addresses
        .iter()
        .filter(|a| a.kind == "cloudflare")
        .collect();
    assert_eq!(public.len(), 1);
    assert!(!public[0].default);
    assert!(status.pairing_url.unwrap().starts_with("http://127.0.0.1:"));

    // The website hears the public address (so it frames it).
    let report = loop {
        let reports = site.until_called("/api/machine/report").await;
        let last: serde_json::Value = serde_json::from_str(&reports.last().unwrap().1).unwrap();
        if !last["url"].is_null() {
            break last;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(report["url"], format!("https://{TUNNEL}"));
    assert_eq!(report["public"], true);

    // Nothing but the page shell without a session from the website.
    let page = via_tunnel(&fx, "GET", "/", "198.51.100.7", &[], "").await;
    assert_eq!(page.status, 200);
    let who = via_tunnel(&fx, "GET", "/api/session", "198.51.100.7", &[], "").await;
    assert_eq!(who.status, 401);
    assert_eq!(who.json()["pairing"], false, "{who:?}");
    let app = via_tunnel(&fx, "GET", "/loft_web.js", "198.51.100.7", &[], "").await;
    assert_eq!(app.status, 401);
    let file = via_tunnel(
        &fx,
        "GET",
        "/api/file?path=%2Fetc%2Fhosts",
        "198.51.100.7",
        &[],
        "",
    )
    .await;
    assert_eq!(file.status, 401);

    // No pairing there, not even with the right token.
    let body = serde_json::json!({ "token": fx.token() }).to_string();
    let paired = via_tunnel(
        &fx,
        "POST",
        "/api/pair",
        "198.51.100.7",
        &[("Content-Type", "application/json")],
        &body,
    )
    .await;
    assert_eq!(paired.status, 403, "{paired:?}");
    assert_eq!(paired.json()["error"], "pairing_off_here");

    // A session from pairing (here, on this computer) doesn't count there.
    let cookie = fx.pair().await;
    let borrowed = via_tunnel(
        &fx,
        "GET",
        "/api/session",
        "198.51.100.7",
        &[("Cookie", &cookie)],
        "",
    )
    .await;
    assert_eq!(borrowed.status, 401);
    let ws = via_tunnel(
        &fx,
        "GET",
        "/ws",
        "198.51.100.7",
        &[
            ("Cookie", &cookie),
            ("Connection", "Upgrade"),
            ("Upgrade", "websocket"),
            ("Sec-WebSocket-Version", "13"),
            ("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ=="),
        ],
        "",
    )
    .await;
    assert_eq!(ws.status, 401, "{ws:?}");

    // Only the linked website may frame the public name; nothing may frame
    // this computer's own address.
    let framer = format!("http://{}", site.addr);
    let csp = page.header("content-security-policy").unwrap();
    assert!(csp.ends_with(&format!("frame-ancestors {framer}")), "{csp}");
    assert!(page.header("x-frame-options").is_none(), "{page:?}");
    let local = fx.get("/", &[]).await;
    assert!(
        local
            .header("content-security-policy")
            .unwrap()
            .ends_with("frame-ancestors 'none'")
    );
    assert_eq!(local.header("x-frame-options"), Some("DENY"));

    // A ticket from the website is the way in. Inside the website's frame
    // the cookie is partitioned; in a tab of its own, strict.
    let origin = format!("https://{TUNNEL}");
    let in_frame = serde_json::json!({
        "ticket": ticket(SECRET, &origin, serde_json::json!({})),
        "framed": true,
    })
    .to_string();
    let reply = via_tunnel(
        &fx,
        "POST",
        "/api/ticket",
        "198.51.100.7",
        &[("Content-Type", "application/json")],
        &in_frame,
    )
    .await;
    assert_eq!(reply.status, 200, "{reply:?}");
    let set = reply.header("set-cookie").unwrap();
    for attr in ["; Secure", "; HttpOnly", "; SameSite=None", "; Partitioned"] {
        assert!(set.contains(attr), "{attr} in {set}");
    }
    let session = set.split(';').next().unwrap().to_owned();
    let mine = via_tunnel(
        &fx,
        "GET",
        "/api/session",
        "198.51.100.7",
        &[("Cookie", &session)],
        "",
    )
    .await;
    assert_eq!(mine.status, 200);
    let app = via_tunnel(
        &fx,
        "GET",
        "/loft_web.js",
        "198.51.100.7",
        &[("Cookie", &session)],
        "",
    )
    .await;
    assert_eq!(app.status, 200);
    let whole_tab = serde_json::json!({
        "ticket": ticket(SECRET, &origin, serde_json::json!({})),
    })
    .to_string();
    let reply = via_tunnel(
        &fx,
        "POST",
        "/api/ticket",
        "198.51.100.7",
        &[("Content-Type", "application/json")],
        &whole_tab,
    )
    .await;
    assert_eq!(reply.status, 200, "{reply:?}");
    let set = reply.header("set-cookie").unwrap();
    assert!(
        set.contains("SameSite=Strict") && !set.contains("Partitioned"),
        "{set}"
    );
    // Listed by the browser's address as Cloudflare saw it.
    let sessions = fx.daemon.web.status().sessions;
    assert!(
        sessions.iter().any(|s| s.addr == "198.51.100.7"),
        "{sessions:?}"
    );

    // Signing out clears the partitioned cookie as well.
    let out = via_tunnel(
        &fx,
        "POST",
        "/api/logout",
        "198.51.100.7",
        &[("Cookie", &session)],
        "",
    )
    .await;
    assert_eq!(out.status, 200, "{out:?}");
    assert!(
        out.headers
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("set-cookie")
                && v.contains("Partitioned")
                && v.contains("Max-Age=0")),
        "{out:?}"
    );

    // Wrong tickets lock out the one client sending them, keyed by the
    // address Cloudflare saw.
    let wrong = || {
        serde_json::json!({ "ticket": ticket("not-the-key-not-the-key-not-the-key-not-the", &origin, serde_json::json!({})) })
            .to_string()
    };
    let mut last = 0;
    for _ in 0..6 {
        last = via_tunnel(
            &fx,
            "POST",
            "/api/ticket",
            "198.51.100.66",
            &[("Content-Type", "application/json")],
            &wrong(),
        )
        .await
        .status;
    }
    assert_eq!(last, 429, "locked out");
    let other = via_tunnel(
        &fx,
        "POST",
        "/api/ticket",
        "198.51.100.67",
        &[("Content-Type", "application/json")],
        &wrong(),
    )
    .await;
    assert_eq!(other.status, 401, "another client isn't");

    // Turned off: cloudflared stops, and the name is no longer ours.
    let pid = std::fs::read_to_string(cf.path().join("run.pid")).unwrap();
    assert!(alive(&pid));
    std::fs::write(fx.paths.config_file(), "[web]\nenabled = true\nport = 0\n").unwrap();
    let local = fx.local().await;
    local.request(Request::ReloadConfig).await.unwrap();
    until(&fx, "the tunnel off", |s| s.tunnel.is_none()).await;
    for _ in 0..100 {
        if !alive(&pid) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!alive(&pid), "cloudflared stopped");
    let now_at = fx.daemon.web.local_addr().unwrap();
    let gone = send(now_at, &request("GET", "/", &[("Host", TUNNEL)], "")).await;
    assert_eq!(gone.status, 403);
}

/// A browser that offers `deflate` gets large messages compressed (a thread
/// can be megabytes, and a phone's link slow); small ones, and every message to
/// a browser that doesn't offer it, stay text.
#[tokio::test]
async fn large_messages_come_compressed_when_the_browser_offers() {
    let f = start().await;
    let project = f.dir.path().join("proj");
    std::fs::create_dir_all(&project).unwrap();
    let local = f.local().await;
    let Response::Project { project } = local
        .request(Request::AddProject {
            path: project.to_string_lossy().into_owned(),
            name: None,
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    let Response::Thread { thread } = local
        .request(Request::CreateThread {
            project_id: project.id,
            harness: HarnessId(HarnessId::FAKE.into()),
            title: None,
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    let long = "a long message to the agent. ".repeat(2000);
    local
        .request(Request::SendMessage {
            thread_id: thread.id.clone(),
            text: long.clone(),
            attachments: Vec::new(),
        })
        .await
        .unwrap();

    for offered in [true, false] {
        let cookie = f.pair().await;
        let mut socket = Socket(
            f.ws(&[("Cookie", &cookie), ("Origin", &f.origin())])
                .await
                .unwrap(),
        );
        socket
            .send(&ClientMsg::Hello(Hello {
                protocol_version: PROTOCOL_VERSION,
                client_kind: ClientKind::LocalUi,
                client_build: "test".into(),
                capabilities: if offered {
                    vec![DEFLATE.into()]
                } else {
                    Vec::new()
                },
            }))
            .await;
        // The welcome is small: text either way.
        assert!(matches!(socket.recv().await, ServerMsg::Welcome(_)));
        socket
            .send(&ClientMsg::Subscribe {
                sub_id: 1,
                topic: Topic::Thread(thread.id.clone()),
            })
            .await;
        let snapshot = loop {
            let json = match socket.next().await.expect("a message") {
                Message::Binary(packed) => {
                    assert!(offered, "compressed for a browser that didn't offer");
                    let json = miniz_oxide::inflate::decompress_to_vec(&packed).unwrap();
                    assert!(json.len() >= DEFLATE_FROM);
                    assert!(
                        packed.len() * 4 < json.len(),
                        "{} of {}",
                        packed.len(),
                        json.len()
                    );
                    json
                }
                Message::Text(text) => {
                    if offered {
                        assert!(text.len() < DEFLATE_FROM, "large and still text");
                    }
                    text.as_bytes().to_vec()
                }
                other => panic!("{other:?}"),
            };
            let msg: ServerMsg = serde_json::from_slice(&json).unwrap();
            if matches!(msg, ServerMsg::Snapshot { sub_id: 1, .. }) {
                break json;
            }
        };
        assert!(
            String::from_utf8_lossy(&snapshot).contains(long.trim_end()),
            "the message is in the snapshot"
        );
    }
}

/// A tunnel of that name made before (by a setup that stopped halfway, or
/// another home): found and reused, its credentials fetched again.
#[cfg(unix)] // fake_cloudflared
#[tokio::test]
async fn a_tunnel_made_before_is_reused() {
    let cf = tempfile::tempdir().unwrap();
    let cli = fake_cloudflared(cf.path());
    std::fs::write(cf.path().join("exists"), "").unwrap();
    let fx = start_seeded(
        &format!(
            "tunnel = \"{TUNNEL}\"\ncloudflared_cli = \"{}\"",
            cli.display()
        ),
        |paths| {
            // What the halfway setup left: read-only credentials.
            std::fs::create_dir_all(paths.web_dir()).unwrap();
            let left = paths.web_dir().join("cloudflare-tunnel.json");
            std::fs::write(&left, "{}").unwrap();
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&left, std::fs::Permissions::from_mode(0o400)).unwrap();
        },
    )
    .await;
    let status = until(&fx, "the tunnel", |s| {
        s.tunnel.as_ref().is_some_and(|t| t.state == "on")
    })
    .await;
    assert_eq!(
        status.tunnel.unwrap().url,
        Some(format!("https://{TUNNEL}"))
    );
    let calls = std::fs::read_to_string(cf.path().join("calls.log")).unwrap();
    assert!(calls.contains("list --output json --name"), "{calls}");
    assert!(calls.contains("token --cred-file"), "{calls}");
    assert!(calls.contains("run --credentials-file"), "{calls}");

    // cloudflared stops by itself (killed, crashed): noticed at once, not
    // "on" meanwhile, and started again without waiting for the minute.
    let first = std::fs::read_to_string(cf.path().join("run.pid")).unwrap();
    std::process::Command::new("kill")
        .arg(first.trim())
        .status()
        .unwrap();
    let mut pid = first.clone();
    for _ in 0..100 {
        pid = std::fs::read_to_string(cf.path().join("run.pid")).unwrap();
        if pid != first && alive(&pid) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_ne!(pid, first, "started again within seconds");
    until(&fx, "the tunnel back", |s| {
        s.tunnel.as_ref().is_some_and(|t| t.state == "on")
    })
    .await;
    fx.daemon.shutdown().await;
    for _ in 0..100 {
        if !alive(&pid) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!alive(&pid), "the daemon stopping stops cloudflared");
}

const QUICK_HOST: &str = "shiny-river-otter-lamp.trycloudflare.com";

/// A stand-in `cloudflared` for a quick tunnel: with `--url` and no `run`,
/// it notes its arguments and `HOME`, prints the name Cloudflare gave it
/// (as the real one does, in a box) and that it connected, then waits.
#[cfg(unix)] // a shell script
fn fake_quick_cloudflared(dir: &std::path::Path) -> std::path::PathBuf {
    let script = r#"#!/bin/sh
DIR='@DIR@'
echo "$@" >> "$DIR/calls.log"
echo "$HOME" > "$DIR/home.log"
echo $$ > "$DIR/run.pid"
echo "2026-11-17T00:00:00Z INF Requesting new quick Tunnel on trycloudflare.com..." >&2
echo "2026-11-17T00:00:01Z INF |  https://@HOST@                    |" >&2
echo "2026-11-17T00:00:02Z INF Registered tunnel connection connIndex=0" >&2
exec sleep 600
"#
    .replace("@DIR@", &dir.display().to_string())
    .replace("@HOST@", QUICK_HOST);
    let bin = dir.join("cloudflared");
    std::fs::write(&bin, script).unwrap();
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

/// A request to `host` as `cloudflared` passes it on (see [`via_tunnel`]).
async fn via_host(fx: &Fixture, host: &str, method: &str, path: &str, body: &str) -> Reply {
    let origin = format!("https://{host}");
    let headers = [
        ("Host", host),
        ("Origin", origin.as_str()),
        ("CF-Connecting-IP", "198.51.100.7"),
        ("Content-Type", "application/json"),
    ];
    send(fx.addr, &request(method, path, &headers, body)).await
}

/// A quick tunnel (no Cloudflare account): it runs only while this
/// computer is linked to the website, its random name is the public one
/// (website tickets only, no pairing), the website is told it, and it
/// stops when the computer is unlinked.
#[cfg(unix)] // fake_quick_cloudflared
#[tokio::test]
async fn a_quick_tunnel_runs_only_while_linked() {
    // Not linked: held, with the reason; cloudflared never runs.
    let cf = tempfile::tempdir().unwrap();
    let cli = fake_quick_cloudflared(cf.path());
    let fx = start_with(&format!(
        "tunnel = \"quick\"\ncloudflared_cli = \"{}\"",
        cli.display()
    ))
    .await;
    let status = until(&fx, "the tunnel held", |s| {
        s.tunnel.as_ref().is_some_and(|t| t.state == "waiting")
    })
    .await;
    let why = status.tunnel.unwrap().error.unwrap();
    assert!(why.contains("Link this computer"), "{why}");
    assert!(!cf.path().join("calls.log").exists());
    drop(fx);

    // Linked: it runs, as a quick tunnel, away from the user's ~/.cloudflared.
    let site = FakeSite::start().await;
    let cf = tempfile::tempdir().unwrap();
    let cli = fake_quick_cloudflared(cf.path());
    let fx = start_seeded(
        &format!(
            "tunnel = \"quick\"\ncloudflared_cli = \"{}\"\nwebsite = \"http://{}\"",
            cli.display(),
            site.addr
        ),
        |paths| {
            linked(paths);
            let file = paths.web_dir().join("website.json");
            let mut json: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
            json["website"] = format!("http://{}", site.addr).into();
            std::fs::write(&file, json.to_string()).unwrap();
        },
    )
    .await;
    let status = until(&fx, "the quick tunnel", |s| {
        s.tunnel
            .as_ref()
            .is_some_and(|t| t.state == "on" && t.url.is_some())
    })
    .await;
    assert_eq!(
        status.tunnel.unwrap().url,
        Some(format!("https://{QUICK_HOST}"))
    );
    let calls = std::fs::read_to_string(cf.path().join("calls.log")).unwrap();
    assert!(
        calls.contains(&format!("--url http://127.0.0.1:{}", fx.addr.port())),
        "{calls}"
    );
    assert!(
        !calls.contains(" run"),
        "a quick tunnel, not a named one: {calls}"
    );
    assert!(
        !calls.contains("create"),
        "nothing made in an account: {calls}"
    );
    let home = std::fs::read_to_string(cf.path().join("home.log")).unwrap();
    assert!(
        home.trim()
            .starts_with(&*fx.paths.web_dir().to_string_lossy()),
        "{home}"
    );

    // The website is told the random name, as a public address.
    let report = loop {
        let reports = site.until_called("/api/machine/report").await;
        let last: serde_json::Value = serde_json::from_str(&reports.last().unwrap().1).unwrap();
        if !last["url"].is_null() {
            break last;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(report["url"], format!("https://{QUICK_HOST}"));
    assert_eq!(report["public"], true);

    // On that name: no pairing, nothing without a session, a website
    // ticket gets in.
    let body = serde_json::json!({ "token": fx.token() }).to_string();
    let paired = via_host(&fx, QUICK_HOST, "POST", "/api/pair", &body).await;
    assert_eq!(paired.status, 403, "{paired:?}");
    assert_eq!(paired.json()["error"], "pairing_off_here");
    let who = via_host(&fx, QUICK_HOST, "GET", "/api/session", "").await;
    assert_eq!(who.status, 401);
    let origin = format!("https://{QUICK_HOST}");
    let ticket_body = serde_json::json!({
        "ticket": ticket(SECRET, &origin, serde_json::json!({})),
        "framed": true,
    })
    .to_string();
    let reply = via_host(&fx, QUICK_HOST, "POST", "/api/ticket", &ticket_body).await;
    assert_eq!(reply.status, 200, "{reply:?}");
    // Any other trycloudflare name is refused outright.
    let other = via_host(&fx, "someone-else.trycloudflare.com", "GET", "/", "").await;
    assert_ne!(other.status, 200, "{other:?}");

    // Unlinked: cloudflared stops, and the name is refused.
    let pid = std::fs::read_to_string(cf.path().join("run.pid")).unwrap();
    let local = fx.local().await;
    local.request(Request::WebUnlink).await.unwrap();
    until(&fx, "the tunnel held again", |s| {
        s.tunnel.as_ref().is_some_and(|t| t.state == "waiting")
    })
    .await;
    for _ in 0..100 {
        if !alive(&pid) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!alive(&pid), "cloudflared stopped");
    let after = via_host(&fx, QUICK_HOST, "GET", "/api/session", "").await;
    assert_ne!(after.status, 200, "{after:?}");
}

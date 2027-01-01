//! Small HTTPS reads (the agents' latest releases, Agentloft's own) and the
//! download of a newer Agentloft.

use sha2::Digest as _;
use std::io::{Read as _, Write as _};
use std::path::Path;
use std::time::Duration;

fn agent(timeout: Duration) -> ureq::Agent {
    use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
    // Cargo.toml picks the TLS stack per platform; ureq has to be told which
    // (and, with the OS's stack, to trust the OS's certificates).
    let (provider, roots) = if cfg!(any(target_os = "macos", windows)) {
        (TlsProvider::NativeTls, RootCerts::PlatformVerifier)
    } else {
        (TlsProvider::Rustls, RootCerts::WebPki)
    };
    ureq::Agent::config_builder()
        .tls_config(
            TlsConfig::builder()
                .provider(provider)
                .root_certs(roots)
                .build(),
        )
        .timeout_global(Some(timeout))
        .user_agent("agentloft")
        .build()
        .into()
}

/// The body of `url`, up to `limit` bytes, given five seconds (an agent's
/// status waits on it the first time).
pub(crate) fn get_text(url: &str, limit: u64) -> anyhow::Result<String> {
    Ok(agent(Duration::from_secs(5))
        .get(url)
        .call()?
        .body_mut()
        .with_config()
        .limit(limit)
        .read_to_string()?)
}

/// Write `url`'s body to `file`, up to `limit` bytes, given half an hour.
/// Calls `on_progress` with bytes written so far and answers its SHA-256.
pub(crate) fn download(
    url: &str,
    file: &Path,
    limit: u64,
    on_progress: &dyn Fn(u64),
) -> anyhow::Result<String> {
    let mut response = agent(Duration::from_secs(30 * 60)).get(url).call()?;
    let mut body = response.body_mut().with_config().limit(limit).reader();
    let mut out = std::fs::File::create(file)?;
    let mut sum = sha2::Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut done = 0u64;
    loop {
        let n = body.read(&mut buf)?;
        if n == 0 {
            break;
        }
        sum.update(&buf[..n]);
        out.write_all(&buf[..n])?;
        done += n as u64;
        on_progress(done);
    }
    out.sync_all()?;
    Ok(sum.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

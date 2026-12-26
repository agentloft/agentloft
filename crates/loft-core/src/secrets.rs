//! Out-of-band secret delivery on the host machine.
//!
//! Secrets submitted by the user (desktop or mobile web UI) go straight from
//! the client request to disk here and never enter chat history, SQLite
//! transcripts, event broadcasts, logs, or LLM tool outputs.

use crate::{CoreResult, expand_tilde};
use loft_protocol::{
    DEFAULT_SECRET_TTL_SECONDS, ErrorBody, ErrorCode, MAX_SECRET_TTL_SECONDS,
    MIN_SECRET_TTL_SECONDS, SecretPrompt, SecretString, SecretTarget,
};
use std::io::Write as _;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

const MAX_LABEL_CHARS: usize = 200;
const MAX_REASON_CHARS: usize = 1_000;
const MAX_ENV_KEY_CHARS: usize = 128;
const MAX_SECRET_BYTES: usize = 256 * 1024;
const EPHEMERAL_PREFIX: &str = "secret-";

fn bad(msg: impl Into<String>) -> ErrorBody {
    ErrorBody::new(ErrorCode::BadRequest, msg)
}

fn internal_io(what: &str, err: std::io::Error) -> ErrorBody {
    ErrorBody::new(ErrorCode::Internal, format!("{what}: {err}"))
}

/// Validate an agent's secret request and resolve its exact host destination
/// BEFORE prompting the user, so the UI shows the real path they are approving.
pub(crate) fn validate_and_resolve(
    label: String,
    reason: String,
    target: SecretTarget,
    thread_cwd: &str,
    secrets_dir: &Path,
) -> CoreResult<SecretPrompt> {
    let label = label.trim().to_owned();
    if label.is_empty() {
        return Err(bad("secret label is required"));
    }
    if label.chars().count() > MAX_LABEL_CHARS {
        return Err(bad(format!(
            "secret label must be at most {MAX_LABEL_CHARS} characters"
        )));
    }
    let reason = reason.trim().to_owned();
    if reason.chars().count() > MAX_REASON_CHARS {
        return Err(bad(format!(
            "secret reason must be at most {MAX_REASON_CHARS} characters"
        )));
    }

    let (target, resolved_path) = match target {
        SecretTarget::EphemeralFile { ttl_seconds } => {
            let ttl = if ttl_seconds == 0 {
                DEFAULT_SECRET_TTL_SECONDS
            } else {
                ttl_seconds
            };
            if !(MIN_SECRET_TTL_SECONDS..=MAX_SECRET_TTL_SECONDS).contains(&ttl) {
                return Err(bad(format!(
                    "ttl_seconds must be between {MIN_SECRET_TTL_SECONDS} and {MAX_SECRET_TTL_SECONDS}"
                )));
            }
            let dir = loft_config::canonicalize(secrets_dir)
                .unwrap_or_else(|_| secrets_dir.to_path_buf());
            (
                SecretTarget::EphemeralFile { ttl_seconds: ttl },
                dir.to_string_lossy().into_owned(),
            )
        }
        SecretTarget::File {
            path,
            append_newline,
        } => {
            let resolved = resolve_target_path(&path, thread_cwd)?;
            let resolved_str = resolved.to_string_lossy().into_owned();
            (
                SecretTarget::File {
                    path: resolved_str.clone(),
                    append_newline,
                },
                resolved_str,
            )
        }
        SecretTarget::EnvFile { path, env_key } => {
            let key = validate_env_key(&env_key)?;
            let resolved = resolve_target_path(&path, thread_cwd)?;
            let resolved_str = resolved.to_string_lossy().into_owned();
            (
                SecretTarget::EnvFile {
                    path: resolved_str.clone(),
                    env_key: key,
                },
                resolved_str,
            )
        }
    };

    Ok(SecretPrompt {
        label,
        reason,
        target,
        resolved_path,
    })
}

/// Validate a POSIX / dotenv environment variable identifier.
fn validate_env_key(raw: &str) -> CoreResult<String> {
    let key = raw.trim();
    if key.is_empty() || key.len() > MAX_ENV_KEY_CHARS {
        return Err(bad(format!(
            "env_key must be 1..={MAX_ENV_KEY_CHARS} ASCII identifier characters"
        )));
    }
    let mut chars = key.chars();
    let first = chars.next().unwrap();
    if !(first.is_ascii_alphabetic() || first == '_')
        || !chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return Err(bad(
            "env_key must match ^[A-Za-z_][A-Za-z0-9_]*$ (e.g. OPENAI_API_KEY)",
        ));
    }
    Ok(key.to_owned())
}

/// Resolve a file path (relative to `thread_cwd` or absolute / `~`),
/// canonicalizing its deepest existing ancestor without Windows `\\?\` prefixes
/// and rejecting symlinks, directories, NUL bytes, and `..` in non-existent tails.
fn resolve_target_path(raw: &str, thread_cwd: &str) -> CoreResult<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return Err(bad("destination file path is required"));
    }
    let expanded = expand_tilde(trimmed);
    let candidate = if expanded.is_absolute() {
        expanded
    } else {
        Path::new(thread_cwd).join(expanded)
    };

    // Walk up until an existing ancestor can be canonicalized; reject `..`
    // inside non-existent path tails.
    let mut existing = candidate.clone();
    let mut tail = Vec::new();
    let resolved = loop {
        match loft_config::canonicalize(&existing) {
            Ok(real) => {
                let mut out = real;
                for part in tail.iter().rev() {
                    out.push(part);
                }
                break out;
            }
            Err(_) => {
                let name = existing
                    .file_name()
                    .ok_or_else(|| bad("destination path has no valid ancestor"))?
                    .to_owned();
                if matches!(
                    existing.components().next_back(),
                    Some(Component::ParentDir | Component::CurDir)
                ) {
                    return Err(bad("destination path cannot use '..' in a missing folder"));
                }
                tail.push(name);
                existing = existing
                    .parent()
                    .ok_or_else(|| bad("destination path has no parent"))?
                    .to_path_buf();
            }
        }
    };

    // Refuse symlinks and existing directories at the destination itself.
    if let Ok(meta) = std::fs::symlink_metadata(&resolved) {
        if meta.file_type().is_symlink() {
            return Err(bad("destination path cannot be a symlink"));
        }
        if meta.is_dir() {
            return Err(bad("destination path is a directory, not a file"));
        }
    }
    Ok(resolved)
}

/// Write `value` directly to the approved destination on disk and return ONLY
/// non-secret metadata for the waiting agent tool call.
pub(crate) fn deliver_secret(
    secrets_dir: &Path,
    prompt: &SecretPrompt,
    value: &SecretString,
) -> CoreResult<serde_json::Value> {
    let secret = value.expose();
    if secret.is_empty() {
        return Err(bad("secret value cannot be empty"));
    }
    if secret.len() > MAX_SECRET_BYTES {
        return Err(bad(format!(
            "secret exceeds maximum size ({MAX_SECRET_BYTES} bytes)"
        )));
    }

    match &prompt.target {
        SecretTarget::EphemeralFile { ttl_seconds } => {
            loft_config::private_dir(secrets_dir)
                .map_err(|e| internal_io("prepare private secrets directory", e))?;
            let dir = loft_config::canonicalize(secrets_dir)
                .unwrap_or_else(|_| secrets_dir.to_path_buf());
            let name = format!("{EPHEMERAL_PREFIX}{}", uuid::Uuid::new_v4());
            let dest = dir.join(&name);
            write_restricted_atomic(&dest, secret.as_bytes())
                .map_err(|e| internal_io("write ephemeral secret file", e))?;
            let final_path = loft_config::canonicalize(&dest).unwrap_or(dest);

            // Schedule automatic shred & deletion after TTL.
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let to_remove = final_path.clone();
                let ttl = Duration::from_secs(*ttl_seconds);
                handle.spawn(async move {
                    tokio::time::sleep(ttl).await;
                    let _ = tokio::task::spawn_blocking(move || shred_and_remove(&to_remove)).await;
                });
            }

            Ok(serde_json::json!({
                "status": "provided",
                "target": {
                    "kind": "ephemeral_file",
                    "path": final_path.to_string_lossy(),
                },
                "expires_in_seconds": ttl_seconds,
                "note": "Secret written to a private temporary file. Read it directly from your local command (e.g. stdin, file flag, or subshell) without printing its contents, and call delete_secret when finished."
            }))
        }
        SecretTarget::File { append_newline, .. } => {
            let dest = PathBuf::from(&prompt.resolved_path);
            ensure_writable_file_dest(&dest)?;
            let mut bytes = secret.as_bytes().to_vec();
            if *append_newline && !bytes.ends_with(b"\n") {
                bytes.push(b'\n');
            }
            let result = write_restricted_atomic(&dest, &bytes)
                .map_err(|e| internal_io("write secret file", e));
            bytes.fill(0);
            result?;

            Ok(serde_json::json!({
                "status": "provided",
                "target": {
                    "kind": "file",
                    "path": prompt.resolved_path,
                },
                "note": "Secret written directly to the file with restricted permissions. Consume it from your local commands without printing its contents."
            }))
        }
        SecretTarget::EnvFile { env_key, .. } => {
            if secret.contains('\0') {
                return Err(bad("env_file secret cannot contain NUL bytes"));
            }
            let dest = PathBuf::from(&prompt.resolved_path);
            ensure_writable_file_dest(&dest)?;
            let existing = match std::fs::read_to_string(&dest) {
                Ok(text) => text,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
                Err(err) => return Err(internal_io("read existing env file", err)),
            };
            let mut updated = upsert_env_line(&existing, env_key, secret);
            let result = write_restricted_atomic(&dest, updated.as_bytes())
                .map_err(|e| internal_io("write env file", e));
            // Zero the temporary buffer that held the updated file contents.
            let mut zero = std::mem::take(&mut updated).into_bytes();
            zero.fill(0);
            result?;

            Ok(serde_json::json!({
                "status": "provided",
                "target": {
                    "kind": "env_file",
                    "path": prompt.resolved_path,
                    "env_key": env_key,
                },
                "note": "Secret written to the env file. Load it directly in your local command without printing its value."
            }))
        }
    }
}

/// Immediately shred and delete an ephemeral secret file inside `secrets_dir`.
/// Refuses any path outside `secrets_dir`, symlinks, or non-ephemeral files.
pub(crate) fn delete_ephemeral(secrets_dir: &Path, raw_path: &str) -> CoreResult<()> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return Err(bad("path is required"));
    }
    let dir = loft_config::canonicalize(secrets_dir).map_err(|_| {
        ErrorBody::new(
            ErrorCode::NotFound,
            "ephemeral secret file does not exist (already deleted or expired)",
        )
    })?;
    let path = PathBuf::from(trimmed);
    let meta = std::fs::symlink_metadata(&path).map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            ErrorBody::new(
                ErrorCode::NotFound,
                "ephemeral secret file does not exist (already deleted or expired)",
            )
        } else {
            internal_io("inspect secret file", err)
        }
    })?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(ErrorBody::new(
            ErrorCode::Forbidden,
            "delete_secret only removes ephemeral secret files created by request_secret",
        ));
    }
    let canonical =
        loft_config::canonicalize(&path).map_err(|e| internal_io("resolve secret file path", e))?;
    let in_dir = canonical.parent() == Some(dir.as_path());
    let has_prefix = canonical
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with(EPHEMERAL_PREFIX));
    if !in_dir || !has_prefix {
        return Err(ErrorBody::new(
            ErrorCode::Forbidden,
            "delete_secret only removes ephemeral secret files created by request_secret",
        ));
    }
    shred_and_remove(&canonical);
    Ok(())
}

/// Best-effort overwrite with zeros and remove any leftover ephemeral secret
/// files (called at daemon startup recovery and shutdown).
pub(crate) fn sweep_secrets_dir(secrets_dir: &Path) {
    let Ok(entries) = std::fs::read_dir(secrets_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            continue;
        }
        let is_secret = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with(EPHEMERAL_PREFIX));
        if is_secret {
            shred_and_remove(&path);
        }
    }
}

/// Best-effort zero-overwrite and delete a single secret file.
pub(crate) fn shred_and_remove(path: &Path) {
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() || !meta.is_file() {
            return;
        }
        let len = (meta.len() as usize).min(MAX_SECRET_BYTES * 2);
        if len > 0
            && let Ok(mut f) = std::fs::OpenOptions::new().write(true).open(path)
        {
            let zeros = vec![0u8; len];
            let _ = f.write_all(&zeros);
            let _ = f.sync_all();
        }
        let _ = std::fs::remove_file(path);
    }
}

fn ensure_writable_file_dest(dest: &Path) -> CoreResult<()> {
    if let Ok(meta) = std::fs::symlink_metadata(dest) {
        if meta.file_type().is_symlink() {
            return Err(bad("destination path cannot be a symlink"));
        }
        if meta.is_dir() {
            return Err(bad("destination path is a directory, not a file"));
        }
    }
    if let Some(parent) = dest.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .map_err(|e| internal_io("create destination parent directory", e))?;
    }
    Ok(())
}

/// Write `bytes` atomically via a unique sibling temp file created with `0600`
/// permissions on Unix, then rename into place.
fn write_restricted_atomic(dest: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let parent = dest.parent().unwrap_or_else(|| Path::new("."));
    let tmp = parent.join(format!(".agentloft-secret-{}.tmp", uuid::Uuid::new_v4()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let write_res = (|| -> std::io::Result<()> {
        let mut f = options.open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        shred_and_remove(&tmp);
        return Err(err);
    }
    if let Err(err) = std::fs::rename(&tmp, dest) {
        shred_and_remove(&tmp);
        return Err(err);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(dest, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

/// Format a `.env` value safely: simple ASCII tokens stay bare, anything with
/// spaces, quotes, `#`, `$`, `` ` ``, backslashes, or newlines is double-quoted
/// and escaped so it cannot inject extra keys or shell expansions.
fn format_env_value(value: &str) -> String {
    let plain = !value.is_empty()
        && value.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'/' | b':' | b'@' | b'+')
        });
    if plain {
        return value.to_owned();
    }
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '$' => out.push_str("\\$"),
            '`' => out.push_str("\\`"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

/// Update `KEY=...` (or `export KEY=...`) in place inside `existing`, or append
/// it at the end while preserving existing lines and line endings.
fn upsert_env_line(existing: &str, key: &str, value: &str) -> String {
    let formatted = format_env_value(value);
    let line_ending = if existing.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let mut out = String::with_capacity(existing.len() + key.len() + formatted.len() + 4);
    let mut replaced = false;

    for raw_line in existing.split_inclusive('\n') {
        let (body, nl) = match raw_line.strip_suffix("\r\n") {
            Some(b) => (b, "\r\n"),
            None => match raw_line.strip_suffix('\n') {
                Some(b) => (b, "\n"),
                None => (raw_line, ""),
            },
        };
        if !replaced && let Some(prefix) = matches_env_key(body, key) {
            out.push_str(prefix);
            out.push_str(key);
            out.push('=');
            out.push_str(&formatted);
            out.push_str(if nl.is_empty() { line_ending } else { nl });
            replaced = true;
        } else {
            out.push_str(raw_line);
        }
    }

    if !replaced {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push_str(line_ending);
        }
        out.push_str(key);
        out.push('=');
        out.push_str(&formatted);
        out.push_str(line_ending);
    }
    out
}

/// If `line` assigns `key` (`KEY=...` or `export KEY=...`), return the leading
/// prefix (`""`, `"export "`, etc.) to preserve.
fn matches_env_key<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let trimmed = line.trim_start();
    let indent = &line[..line.len() - trimmed.len()];
    if let Some(after_export) = trimmed.strip_prefix("export")
        && let Some(first) = after_export.chars().next()
        && first.is_ascii_whitespace()
    {
        let rest = after_export.trim_start();
        if let Some(after_key) = rest.strip_prefix(key)
            && after_key.trim_start().starts_with('=')
        {
            let prefix_len = line.len() - rest.len();
            return Some(&line[..prefix_len]);
        }
    }
    if let Some(after_key) = trimmed.strip_prefix(key)
        && after_key.trim_start().starts_with('=')
    {
        return Some(indent);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_key_validation() {
        assert_eq!(
            validate_env_key("OPENAI_API_KEY").unwrap(),
            "OPENAI_API_KEY"
        );
        assert_eq!(validate_env_key("_PRIVATE_2").unwrap(), "_PRIVATE_2");
        assert!(validate_env_key("").is_err());
        assert!(validate_env_key("1BAD").is_err());
        assert!(validate_env_key("BAD-KEY").is_err());
        assert!(validate_env_key("BAD=KEY").is_err());
        assert!(validate_env_key("BAD\nKEY").is_err());
    }

    #[test]
    fn env_line_upsert_updates_and_escapes() {
        let initial = "# comment\nFOO=bar\nAPI_KEY=old\nexport DB_PASS=old2\n";
        let updated = upsert_env_line(initial, "API_KEY", "s3cr3t! $`\"\nnext");
        assert!(updated.contains("FOO=bar\n"));
        assert!(updated.contains("API_KEY=\"s3cr3t! \\$\\`\\\"\\nnext\"\n"));
        assert!(!updated.contains("API_KEY=old"));

        let updated2 = upsert_env_line(&updated, "DB_PASS", "plain_token-123");
        assert!(updated2.contains("export DB_PASS=plain_token-123\n"));

        let appended = upsert_env_line("FOO=bar", "NEW_KEY", "val123");
        assert_eq!(appended, "FOO=bar\nNEW_KEY=val123\n");
    }

    #[test]
    fn ephemeral_file_delivery_and_delete() {
        let dir = tempfile::tempdir().unwrap();
        let secrets_dir = dir.path().join("secrets");
        let prompt = validate_and_resolve(
            "DB Password".into(),
            "Run migration".into(),
            SecretTarget::EphemeralFile { ttl_seconds: 60 },
            &dir.path().to_string_lossy(),
            &secrets_dir,
        )
        .unwrap();

        let secret = SecretString::new("super-secret-value-42");
        let meta = deliver_secret(&secrets_dir, &prompt, &secret).unwrap();
        assert_eq!(meta["status"], "provided");
        assert_eq!(meta["target"]["kind"], "ephemeral_file");
        assert_eq!(meta["expires_in_seconds"], 60);
        // Response JSON must NEVER contain the secret value.
        assert!(!meta.to_string().contains("super-secret-value-42"));

        let path = PathBuf::from(meta["target"]["path"].as_str().unwrap());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "super-secret-value-42"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(
                std::fs::metadata(&secrets_dir)
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
        }

        // Cannot delete files outside secrets_dir.
        let outside = dir.path().join("outside.txt");
        std::fs::write(&outside, "keep").unwrap();
        assert!(delete_ephemeral(&secrets_dir, &outside.to_string_lossy()).is_err());
        assert!(outside.exists());

        // Can delete the ephemeral file itself.
        delete_ephemeral(&secrets_dir, &path.to_string_lossy()).unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn file_and_env_file_delivery_overwrite_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().to_string_lossy().into_owned();
        let secrets_dir = dir.path().join("secrets");

        // Relative file target resolves inside cwd.
        let file_prompt = validate_and_resolve(
            "TLS key".into(),
            "Write cert key".into(),
            SecretTarget::File {
                path: "certs/server.key".into(),
                append_newline: true,
            },
            &cwd,
            &secrets_dir,
        )
        .unwrap();
        let meta =
            deliver_secret(&secrets_dir, &file_prompt, &SecretString::new("first-key")).unwrap();
        assert!(!meta.to_string().contains("first-key"));
        let key_path = PathBuf::from(&file_prompt.resolved_path);
        assert_eq!(std::fs::read_to_string(&key_path).unwrap(), "first-key\n");

        // Overwrite works cleanly on Windows and Unix.
        deliver_secret(&secrets_dir, &file_prompt, &SecretString::new("second-key")).unwrap();
        assert_eq!(std::fs::read_to_string(&key_path).unwrap(), "second-key\n");

        // Env file creates and updates in place.
        let env_prompt = validate_and_resolve(
            "Stripe API key".into(),
            "Configure local dev".into(),
            SecretTarget::EnvFile {
                path: ".env.local".into(),
                env_key: "STRIPE_SECRET_KEY".into(),
            },
            &cwd,
            &secrets_dir,
        )
        .unwrap();
        std::fs::write(dir.path().join(".env.local"), "EXISTING=1\n").unwrap();
        let env_meta = deliver_secret(
            &secrets_dir,
            &env_prompt,
            &SecretString::new("sk_test_12345"),
        )
        .unwrap();
        assert!(!env_meta.to_string().contains("sk_test_12345"));
        let env_text = std::fs::read_to_string(dir.path().join(".env.local")).unwrap();
        assert!(env_text.contains("EXISTING=1"));
        assert!(env_text.contains("STRIPE_SECRET_KEY=sk_test_12345"));
    }

    #[test]
    fn secret_string_debug_is_redacted() {
        let s = SecretString::new("top-secret-password");
        let dbg = format!("{s:?}");
        assert_eq!(dbg, "[REDACTED]");
        assert!(!dbg.contains("top-secret-password"));
    }
}

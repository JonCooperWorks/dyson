//! Restore allowlisted durable state from Swarm.
use super::{
    HttpState, Resp, authorize_configure, bad_request, json_ok, read_json_capped,
    service_unavailable,
};
use base64::{Engine, engine::general_purpose::STANDARD as B64};
use hyper::Request;
use serde::Deserialize;
use std::path::{Component, Path, PathBuf};

/// State replay carries base64 file bodies.  The sync worker caps source
/// files at 5 MiB, so 8 MiB leaves JSON/base64 headroom without turning
/// the admin surface into a bulk upload endpoint.
const MAX_STATE_FILE_BODY: usize = 8 * 1024 * 1024;
const MAX_STATE_FILE_BYTES: usize = 5 * 1024 * 1024;
/// Cyber mode raises the restore cap to match sidecar's 32 MiB JSON / 16 MiB
/// decoded cap for large run reports and native histories.
const CYBER_MAX_STATE_FILE_BODY: usize = 32 * 1024 * 1024;
const CYBER_MAX_STATE_FILE_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Deserialize)]
struct RestoreStateFileBody {
    namespace: String,
    path: String,
    #[serde(default)]
    mime: Option<String>,
    #[serde(default)]
    deleted: bool,
    #[serde(default)]
    body_b64: Option<String>,
    /// The mirrored file's own modification time (Unix seconds), as Dyson
    /// pushed it. Restored files keep it as their mtime so a replay does
    /// not make every conversation look updated at the roll time.
    updated_at: i64,
}

pub(in super::super) async fn post_state_file(
    req: Request<hyper::body::Incoming>,
    state: &HttpState,
) -> Resp {
    if let Some(resp) = authorize_configure(req.headers(), state).await {
        return resp;
    }
    let cyber_mode = state.cyber_enabled();
    let max_body = if cyber_mode {
        CYBER_MAX_STATE_FILE_BODY
    } else {
        MAX_STATE_FILE_BODY
    };
    let max_decoded = if cyber_mode {
        CYBER_MAX_STATE_FILE_BYTES
    } else {
        MAX_STATE_FILE_BYTES
    };
    let body: RestoreStateFileBody = match read_json_capped(req, max_body).await {
        Ok(b) => b,
        Err(e) => return bad_request(&e),
    };
    let snapshot = state.settings_snapshot();
    let root = match state_root(&snapshot, &body.namespace) {
        Ok(root) => root,
        Err(e) => return bad_request(&e),
    };
    let rel = match clean_relative_path(&body.path) {
        Ok(path) => path,
        Err(e) => return bad_request(&e),
    };
    let rel_path = rel
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => s.to_str(),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/");
    if !crate::swarm_state_sync::is_durable_state_file_path(&body.namespace, &rel_path) {
        return bad_request("state file path is not durable state");
    }
    if cyber_mode {
        let workspace = crate::util::resolve_tilde(snapshot.workspace.connection_string.expose());
        crate::swarm_state_sync::note_cyber_state_file(&workspace);
        if body.namespace == "workspace"
            && (rel_path == "kb/ledger" || rel_path.starts_with("kb/ledger/"))
            && let Err(e) = crate::swarm_state_sync::hold_cyber_ledger(&workspace).await
        {
            return service_unavailable(&format!("could not hold ledger replay lock: {e}"));
        }
    }
    let abs = root.join(&rel);

    if body.deleted {
        return delete_state_file(&abs, &body).await;
    }

    write_state_file(&abs, &body, &rel_path, max_decoded, state).await
}

async fn delete_state_file(abs: &Path, body: &RestoreStateFileBody) -> Resp {
    match tokio::fs::remove_file(abs).await {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return bad_request(&format!("remove {}: {e}", abs.display())),
    }
    json_ok(&serde_json::json!({
        "ok": true,
        "namespace": body.namespace,
        "path": body.path,
        "deleted": true,
    }))
}

async fn write_state_file(
    abs: &Path,
    body: &RestoreStateFileBody,
    rel_path: &str,
    max_decoded: usize,
    state: &HttpState,
) -> Resp {
    let Some(encoded) = body.body_b64.as_deref() else {
        return bad_request("body_b64 is required unless deleted=true");
    };
    let bytes = match B64.decode(encoded) {
        Ok(bytes) => bytes,
        Err(e) => return bad_request(&format!("body_b64 decode: {e}")),
    };
    if bytes.len() > max_decoded {
        return bad_request(&format!(
            "state file exceeds {} MiB",
            max_decoded / (1024 * 1024)
        ));
    }
    if crate::swarm_state_sync::is_zero_byte_chat_transcript(
        &body.namespace,
        rel_path,
        bytes.len() as u64,
    ) {
        return bad_request("zero-byte chat transcripts are not durable state");
    }
    if let Some(parent) = abs.parent()
        && let Err(e) = tokio::fs::create_dir_all(parent).await
    {
        return bad_request(&format!("mkdir {}: {e}", parent.display()));
    }
    let tmp = abs.with_extension("dyson-state-restore.tmp");
    if let Err(e) = tokio::fs::write(&tmp, &bytes).await {
        return bad_request(&format!("write {}: {e}", tmp.display()));
    }
    if let Some(modified) = restored_mtime(body.updated_at, std::time::SystemTime::now())
        && let Err(e) = set_mtime(&tmp, modified).await
    {
        // The content is what matters; a wrong mtime only skews ordering.
        tracing::warn!(path = %tmp.display(), error = %e, "state restore: could not keep mtime");
    }
    if let Err(e) = tokio::fs::rename(&tmp, abs).await {
        let _ = tokio::fs::remove_file(&tmp).await;
        return bad_request(&format!(
            "rename {} -> {}: {e}",
            tmp.display(),
            abs.display()
        ));
    }
    state.observe_replayed_state_file(&body.namespace, rel_path);
    json_ok(&serde_json::json!({
        "ok": true,
        "namespace": body.namespace,
        "path": body.path,
        "mime": body.mime,
        "bytes": bytes.len(),
        "deleted": false,
    }))
}

/// The mtime a restored file should carry: the mirror's recorded time when
/// it is plausible (after 2001, not in the future beyond clock skew).
fn restored_mtime(updated_at: i64, now: std::time::SystemTime) -> Option<std::time::SystemTime> {
    let secs = u64::try_from(updated_at)
        .ok()
        .filter(|s| *s > 1_000_000_000)?;
    let at = std::time::UNIX_EPOCH.checked_add(std::time::Duration::from_secs(secs))?;
    (at <= now + std::time::Duration::from_secs(300)).then_some(at)
}

async fn set_mtime(path: &Path, modified: std::time::SystemTime) -> std::io::Result<()> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)?
            .set_modified(modified)
    })
    .await
    .map_err(std::io::Error::other)?
}

fn state_root(
    settings: &crate::config::Settings,
    namespace: &str,
) -> std::result::Result<PathBuf, String> {
    match namespace {
        "workspace" => Ok(crate::util::resolve_tilde(
            settings.workspace.connection_string.expose(),
        )),
        "chats" => Ok(crate::util::resolve_tilde(
            settings.chat_history.connection_string.expose(),
        )),
        _ => Err(format!("unsupported namespace {namespace:?}")),
    }
}

pub(super) fn clean_relative_path(path: &str) -> std::result::Result<PathBuf, String> {
    if path.is_empty() || path.len() > 2048 || path.contains('\0') {
        return Err("bad path length or nul byte".into());
    }
    if path.starts_with('/') || path.contains('\\') {
        return Err("paths must be relative and slash-separated".into());
    }
    let p = Path::new(path);
    let mut out = PathBuf::new();
    for component in p.components() {
        match component {
            Component::Normal(part) if !part.is_empty() => out.push(part),
            _ => return Err("paths must be clean relative paths".into()),
        }
    }
    if out.as_os_str().is_empty() {
        return Err("path is empty".into());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::restored_mtime;
    use std::time::{Duration, UNIX_EPOCH};

    #[test]
    fn restored_files_keep_the_mirrors_time_when_plausible() {
        let now = UNIX_EPOCH + Duration::from_secs(1_763_200_000);
        assert_eq!(
            restored_mtime(1_763_000_000, now),
            Some(UNIX_EPOCH + Duration::from_secs(1_763_000_000))
        );
        assert_eq!(restored_mtime(-5, now), None);
        assert_eq!(restored_mtime(12, now), None);
        assert_eq!(restored_mtime(1_763_200_000 + 86_400, now), None);
    }
}

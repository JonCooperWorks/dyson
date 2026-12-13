// ===========================================================================
// /api/mind, /api/mind/file — workspace listing + read + write.
//
// Backed by the shared `Workspace` so the operator and the agent see
// the same files; the agent's `workspace` tool writes through the same
// path `post_file` here uses.
// ===========================================================================

use hyper::{Request, StatusCode};

use super::super::responses::{
    Resp, bad_request, json_error, json_ok, not_found, open_workspace, parse_query,
    read_json_capped, safe_workspace_path,
};
use super::super::state::HttpState;
use super::super::wire::{MAX_MIND_BODY, MindWriteBody};

/// In cyber mode `/workspace` holds multi-user `kb/ledger`, `kb/testing`,
/// `kb/glitch`, and hidden `.glitch-ledger` state that must stay strictly
/// behind the operator-gated cyber APIs, never exposed via `/api/mind*`.
fn cyber_mind_path_allowed(rel_path: &str) -> bool {
    let parts: Vec<&str> = rel_path.split('/').filter(|s| !s.is_empty()).collect();
    if parts.iter().any(|p| p.starts_with('.')) {
        return false;
    }
    if parts.len() >= 2 && parts[0] == "kb" && matches!(parts[1], "ledger" | "testing" | "glitch") {
        return false;
    }
    true
}

pub(super) async fn get(state: &HttpState) -> Resp {
    let snapshot = state.settings_snapshot();
    let ws = match open_workspace(&snapshot) {
        Ok(w) => w,
        Err(resp) => return *resp,
    };
    let cyber = state.cyber_enabled();
    let names = ws.list_files();
    let mut files: Vec<serde_json::Value> = Vec::with_capacity(names.len());
    for name in &names {
        if cyber && !cyber_mind_path_allowed(name) {
            continue;
        }
        files.push(serde_json::json!({
            "path": name,
            "size": ws.get(name).map(|c| c.len()).unwrap_or(0),
        }));
    }
    json_ok(&serde_json::json!({
        "backend": snapshot.workspace.backend,
        "files": files,
    }))
}

pub(super) async fn get_file(state: &HttpState, query: &str) -> Resp {
    let path = match parse_query(query).into_iter().find(|(k, _)| k == "path") {
        Some((_, v)) => v,
        None => return bad_request("missing 'path' query parameter"),
    };
    // `Path::join` doesn't sanitise `..` or absolute paths — gate
    // before handing the value to Workspace::get.
    if !safe_workspace_path(&path) {
        return bad_request("invalid workspace path");
    }
    if state.cyber_enabled() && !cyber_mind_path_allowed(&path) {
        return json_error(
            StatusCode::FORBIDDEN,
            "path is managed by the cyber subsystem and cannot be accessed through /api/mind",
        );
    }
    let snapshot = state.settings_snapshot();
    let ws = match open_workspace(&snapshot) {
        Ok(w) => w,
        Err(resp) => return *resp,
    };
    match ws.get(&path) {
        Some(content) => json_ok(&serde_json::json!({ "path": path, "content": content })),
        None => not_found(),
    }
}

pub(super) async fn post_file(req: Request<hyper::body::Incoming>, state: &HttpState) -> Resp {
    let body: MindWriteBody = match read_json_capped(req, MAX_MIND_BODY).await {
        Ok(b) => b,
        Err(e) => return bad_request(&e),
    };
    // `Path::join` doesn't sanitise `..` or absolute paths — gate
    // before handing the value to Workspace::set / save.
    if !safe_workspace_path(&body.path) {
        return bad_request("invalid workspace path");
    }
    if state.cyber_enabled() && !cyber_mind_path_allowed(&body.path) {
        return json_error(
            StatusCode::FORBIDDEN,
            "path is managed by the cyber subsystem and cannot be modified through /api/mind",
        );
    }
    let snapshot = state.settings_snapshot();
    let mut ws = match open_workspace(&snapshot) {
        Ok(w) => w,
        Err(resp) => return *resp,
    };
    ws.set(&body.path, &body.content);
    if let Err(e) = ws.save() {
        return bad_request(&format!("workspace save failed: {e}"));
    }
    json_ok(&serde_json::json!({ "ok": true, "path": body.path }))
}

//! Dyson Cyber HTTP routes (browser `/api/cyber/*` and Swarm-only
//! `/internal/ledger/*`).
//!
//! Only mounted when the process booted with `SWARM_CYBER=1` (`state.cyber` is
//! `Some`). When cyber mode is off, none of these paths exist (404).
//!
//! Security boundaries enforced here (matching Glitch's HTTP surface):
//! - All `/api/cyber/*` routes pass through Dyson's central `authorize_route`
//!   (bearer auth + `X-Dyson-CSRF` on every mutation).
//! - Operator classification (`Who::Operator` vs `Who::Local`) trusts
//!   `x-swarm-user-id` ONLY when bearer auth succeeded (not `DangerousNoAuth`)
//!   AND the TCP peer is not local (not loopback, own VM IP, or Docker bridge).
//! - Runs stay VM-visible, but `user_id` and `investigation` are visible only
//!   to the owning operator (`as_seen_by`), and only the owner may cancel a
//!   user-owned run (`may_drive`), returning 404 otherwise.
//! - Only `Who::Operator` may file runs in an investigation or reach any of
//!   the `/api/cyber/investigations/*` and `/api/cyber/ledger/*` routes;
//!   `Who::Local` receives 404 before the ledger is ever consulted.
//! - Run output, run report files, and native tool-call logs are served as
//!   `text/plain; charset=utf-8` with `X-Content-Type-Options: nosniff`,
//!   `Cache-Control: no-store`, and `Content-Security-Policy: default-src
//!   'none'; frame-ancestors 'none'; sandbox` — never as HTML.
//! - `/internal/ledger/*` routes require verified non-`DangerousNoAuth` bearer
//!   auth from a non-local Swarm peer AND a valid `x-swarm-user-id` header
//!   (401 otherwise), with no CSRF requirement (Swarm is not a browser).

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use dyson_cyber::ledger::Refusal;
use dyson_cyber::operator::{
    ATTACHMENT_HEADER, EVIDENCE_HEADER, ROLE_HEADER, USER_HEADER, Who, stamped,
};
use dyson_cyber::runs::{Owner, RunError};
use dyson_cyber::terminal::{Chunk, Terminal};
use dyson_cyber_ledger::{
    ATTACHMENT_MAX, AttachRequest, AttachedRole, Caller, Cursor, Draft, EventKind, FindingStatus,
    Group, Ledger, LedgerError, NewInvestigation, Ref, SearchQuery, TargetKey, TargetType,
    ToolError, Viewer, attached_initialize, normalise, product_value, tool_schemas,
};
use futures_util::{SinkExt, StreamExt};
use http_body_util::BodyExt;
use hyper::body::Bytes;
use hyper::header::{self, HeaderName, HeaderValue};
use hyper::{HeaderMap, Method, Request, Response, StatusCode};
use hyper_tungstenite::tungstenite::Message;
use serde_json::{Value, json};

use crate::cyber::CyberRuntime;

use super::super::responses::{
    Resp, bad_request, boxed, internal_error, json_error, json_ok, json_status, method_not_allowed,
    not_found, parse_query, plain_text_untrusted, read_json_capped, safe_store_id,
    url_decode_strict,
};
use super::super::state::HttpState;
use super::super::wire::AuthMode;

/// Body cap matching Glitch's `MAX_BODY` for browser cyber JSON mutations.
const MAX_CYBER_BODY: usize = 24_000;
/// Body cap for Swarm internal JSON-RPC / attachment calls.
const MAX_INTERNAL_BODY: usize = 64 * 1024;
/// Maximum long-poll duration for investigation event streams.
const MAX_WAIT: u64 = 25;

/// True iff bearer auth is active (NOT `DangerousNoAuth`) and the request's
/// bearer credential validates.
pub(super) async fn has_verified_bearer(state: &HttpState, headers: &HeaderMap) -> bool {
    if matches!(state.effective_auth_mode(), AuthMode::None) {
        return false;
    }
    state
        .auth_snapshot()
        .validate_request(headers)
        .await
        .is_ok()
}

/// Classify a caller on Dyson Cyber's HTTP surface as `Who::Operator` or
/// `Who::Local`.
pub(super) async fn identify_caller(
    state: &HttpState,
    peer: Option<SocketAddr>,
    headers: &HeaderMap,
) -> Who {
    let Some(cyber) = &state.cyber else {
        return Who::Local;
    };
    let bearer_ok = has_verified_bearer(state, headers).await;
    cyber.peer_classifier.identify(peer, headers, bearer_ok)
}

fn with_no_store(mut resp: Resp) -> Resp {
    if resp.status() != StatusCode::SWITCHING_PROTOCOLS {
        resp.headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    resp
}

fn refusal_resp(refusal: Refusal) -> Resp {
    let mut body = json!({ "error": refusal.message });
    if let Some(Value::Object(extra)) = refusal.extra {
        for (key, value) in extra {
            body[key] = value;
        }
    }
    let status = StatusCode::from_u16(refusal.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    json_status(status, &body)
}

fn run_error_resp(error: RunError) -> Resp {
    match error {
        RunError::Invalid(message) => bad_request(&message),
        RunError::NotFound => not_found(),
        RunError::Io(e) => {
            tracing::warn!(error = %e, "cyber run storage error");
            internal_error("Storage error")
        }
    }
}

fn reply<T: serde::Serialize>(status: StatusCode, result: Result<T, LedgerError>) -> Resp {
    match result {
        Ok(value) => json_status(status, &value),
        Err(e) => refusal_resp(Refusal::from(e)),
    }
}

/// Boxed error response to avoid `clippy::result_large_err` on internal route helpers.
type RouteResult<T> = Result<T, Box<Resp>>;

fn err(resp: Resp) -> Box<Resp> {
    Box::new(resp)
}

/// Read a JSON object body (required non-empty object, capped at `MAX_CYBER_BODY`).
async fn read_json_object(req: Request<hyper::body::Incoming>) -> RouteResult<Value> {
    let value: Value = read_json_capped(req, MAX_CYBER_BODY)
        .await
        .map_err(|msg| err(bad_request(&msg)))?;
    if !value.is_object() {
        return Err(err(bad_request("Expected a JSON object")));
    }
    Ok(value)
}

/// Read an optional JSON object body: accepts either an empty body or a JSON
/// object (used by cancel/close/delete/reject endpoints where callers may send
/// `{}` or an empty body with `X-Dyson-CSRF`).
async fn read_optional_json_object(req: Request<hyper::body::Incoming>) -> RouteResult<Value> {
    let declared_len = req
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok());
    if declared_len == Some(0) {
        return Ok(json!({}));
    }
    if let Some(n) = declared_len
        && n > MAX_CYBER_BODY as u64
    {
        return Err(err(bad_request(&format!(
            "body too large ({n} bytes; max {MAX_CYBER_BODY})"
        ))));
    }
    let has_ct = req.headers().contains_key(header::CONTENT_TYPE);
    let ct_json = req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|t| t.trim().eq_ignore_ascii_case("application/json"));
    let limited = http_body_util::Limited::new(req.into_body(), MAX_CYBER_BODY);
    let bytes = match limited.collect().await {
        Ok(c) => c.to_bytes(),
        Err(e) if e.is::<http_body_util::LengthLimitError>() => {
            return Err(err(bad_request(&format!(
                "body too large (over {MAX_CYBER_BODY} bytes)"
            ))));
        }
        Err(e) => return Err(err(bad_request(&format!("body read: {e}")))),
    };
    if bytes.is_empty() {
        return Ok(json!({}));
    }
    if has_ct && !ct_json {
        return Err(err(bad_request("expected Content-Type: application/json")));
    }
    match serde_json::from_slice::<Value>(&bytes) {
        Ok(value @ Value::Object(_)) => Ok(value),
        Ok(_) => Err(err(bad_request("Expected a JSON object"))),
        Err(_) => Err(err(bad_request("Invalid request"))),
    }
}

/// Per-user visibility rule (Glitch `as_seen_by`): runs stay VM-visible, but
/// `user_id` and `investigation` are shown only to the owning operator.
pub(super) fn as_seen_by(mut record: Value, who: &Who) -> Value {
    let owner = record
        .get("user_id")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let theirs = owner.is_some() && owner.as_deref() == who.user_id();
    if let Value::Object(fields) = &mut record
        && !theirs
    {
        fields.remove("user_id");
        fields.remove("investigation");
    }
    record
}

/// Per-user drive rule (Glitch `may_drive`): anyone may drive a run with no
/// owner; only the owning operator may drive a user-owned run.
pub(super) fn may_drive(owner: Option<&str>, who: &Who) -> bool {
    owner.is_none_or(|owner| who.user_id() == Some(owner))
}

struct Filing {
    user_id: String,
    investigation: String,
    read: Vec<String>,
}

fn extract_filing(request: &mut Value, who: &Who, allow_read: bool) -> RouteResult<Option<Filing>> {
    let Value::Object(fields) = request else {
        return Ok(None);
    };
    let investigation = match fields.remove("investigation") {
        None | Some(Value::Null) => None,
        Some(Value::String(id)) => Some(id),
        Some(_) => return Err(err(bad_request("investigation must be an ID"))),
    };
    let read = match fields.remove("ledger_read") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(ids)) if allow_read => ids
            .into_iter()
            .map(|id| match id {
                Value::String(id) => Ok(id),
                _ => Err(err(bad_request("ledger_read is a list of IDs"))),
            })
            .collect::<RouteResult<_>>()?,
        Some(_) => return Err(err(bad_request("ledger_read is a list of IDs"))),
    };
    let Some(investigation) = investigation else {
        if read.is_empty() {
            return Ok(None);
        }
        return Err(err(bad_request("ledger_read needs an investigation")));
    };
    match who {
        Who::Operator { user_id } => Ok(Some(Filing {
            user_id: user_id.clone(),
            investigation,
            read,
        })),
        Who::Local => Err(err(json_error(
            StatusCode::NOT_FOUND,
            "Unknown investigation",
        ))),
    }
}

fn ledger_access<'a>(cyber: &'a CyberRuntime, who: &Who) -> RouteResult<(Viewer, &'a Arc<Ledger>)> {
    let Who::Operator { user_id } = who else {
        return Err(err(not_found()));
    };
    let viewer = Viewer::operator(user_id).map_err(|_| err(not_found()))?;
    let ledger = cyber.ledger.ledger().map_err(|r| err(refusal_resp(r)))?;
    Ok((viewer, ledger))
}

fn ledger_caller(who: &Who) -> RouteResult<Caller> {
    who.user_id()
        .and_then(|user| Caller::operator(user).ok())
        .ok_or_else(|| err(not_found()))
}

fn text_field(request: &Value, key: &str) -> RouteResult<Option<String>> {
    match request.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.trim().to_owned())),
        Some(_) => Err(err(bad_request(&format!("{key} must be text")))),
    }
}

fn only_fields(request: &Value, allowed: &[&str]) -> RouteResult<()> {
    match request
        .as_object()
        .and_then(|fields| fields.keys().find(|key| !allowed.contains(&key.as_str())))
    {
        Some(key) => Err(err(bad_request(&format!("Unknown field {key}")))),
        None => Ok(()),
    }
}

/// Dispatch browser routes under `/api/cyber/*`. Caller must have already
/// checked `state.cyber.is_some()` and `authorize_route`.
pub(super) async fn dispatch_api(
    req: Request<hyper::body::Incoming>,
    state: Arc<HttpState>,
    method: &Method,
    rest: &[&str],
    peer: Option<SocketAddr>,
) -> Resp {
    let Some(cyber) = state.cyber.clone() else {
        return not_found();
    };
    let who = identify_caller(&state, peer, req.headers()).await;
    let query = req.uri().query().unwrap_or("").to_owned();
    let resp = match (method, rest) {
        // ─── harnesses ────────────────────────────────────────────────
        (&Method::GET, ["harnesses"]) => list_harnesses(&cyber),
        (&Method::POST, ["harnesses", id, "check"]) => check_harness(req, &cyber, id).await,

        // ─── runs ─────────────────────────────────────────────────────
        (_, ["runs", run_rest @ ..]) => {
            dispatch_runs_api(req, &cyber, &who, method, run_rest, &query).await
        }

        // ─── terminals ────────────────────────────────────────────────
        (&Method::GET, ["terminals"]) => json_ok(&cyber.terminals.list()),
        (&Method::POST, ["terminals"]) => create_terminal(req, &cyber).await,
        (&Method::POST, ["terminals", id, "close"]) => close_terminal(req, &cyber, id).await,
        (&Method::GET, ["terminals", id, "socket"]) => terminal_socket(req, &cyber, id),

        // ─── conversation <-> investigation binding ───────────────────
        (&Method::GET, ["conversations", id, "investigation"]) => {
            conversation_investigation(&state, &cyber, &who, id)
        }
        (&Method::POST, ["conversations", id, "investigation"]) => {
            bind_conversation_investigation(req, &state, &cyber, &who, id).await
        }

        // ─── investigations & ledger (operator only) ──────────────────
        (_, ["investigations", inv_rest @ ..]) => {
            dispatch_investigations_api(req, &cyber, &who, method, inv_rest, &query).await
        }
        (&Method::GET, ["ledger", "search"]) => search_ledger(&cyber, &who, &query).await,
        (&Method::GET, ["ledger", "status"]) => ledger_status(&cyber, &who).await,
        (&Method::POST, ["ledger", "status"]) => override_ledger_gate(req, &cyber, &who).await,

        _ => not_found(),
    };
    with_no_store(resp)
}

async fn dispatch_runs_api(
    req: Request<hyper::body::Incoming>,
    cyber: &CyberRuntime,
    who: &Who,
    method: &Method,
    rest: &[&str],
    query: &str,
) -> Resp {
    match (method, rest) {
        (&Method::GET, []) => list_runs(cyber, who, query),
        (&Method::POST, []) => start_run(req, cyber, who).await,
        (&Method::GET, [id]) => get_run(cyber, who, id),
        (&Method::GET, [id, "output"]) => run_output(cyber, id, query),
        (&Method::GET, [id, "files"]) => run_files(cyber, id),
        (&Method::GET, [id, "file", path_segs @ ..]) if !path_segs.is_empty() => {
            run_file(cyber, id, path_segs)
        }
        (&Method::POST, [id, "cancel"]) => cancel_run(req, cyber, who, id).await,
        _ => not_found(),
    }
}

async fn dispatch_investigations_api(
    req: Request<hyper::body::Incoming>,
    cyber: &CyberRuntime,
    who: &Who,
    method: &Method,
    rest: &[&str],
    query: &str,
) -> Resp {
    match (method, rest) {
        (&Method::GET, []) => list_investigations(cyber, who).await,
        (&Method::POST, []) => create_investigation(req, cyber, who).await,
        (&Method::GET, [id]) => show_investigation(cyber, who, id).await,
        (&Method::DELETE, [id]) => delete_investigation(req, cyber, who, id).await,
        (&Method::GET, [id, "events"]) => list_events(cyber, who, id, query).await,
        (&Method::POST, [id, "events"]) => post_event(req, cyber, who, id).await,
        (&Method::GET, [id, "events", event_id]) => get_event(cyber, who, id, event_id).await,
        (&Method::GET, [id, "threads", event_id]) => {
            get_thread(cyber, who, id, event_id, query).await
        }
        (&Method::GET, [id, "findings"]) => list_findings(cyber, who, id).await,
        (&Method::GET, [id, "targets"]) => list_targets(cyber, who, id).await,
        (&Method::GET, [id, "targets", target_id]) => get_target(cyber, who, id, target_id).await,
        (&Method::GET, [id, "tool-calls", event_id, "native"]) => {
            get_native_call(cyber, who, id, event_id).await
        }
        (&Method::GET, [id, "attachments"]) => list_attachments(cyber, who, id).await,
        (&Method::GET, [id, "run-requests"]) => list_run_requests(cyber, who, id).await,
        (&Method::POST, [id, "run-requests", event_id, "approve"]) => {
            approve_run_request(req, cyber, who, id, event_id).await
        }
        (&Method::POST, [id, "run-requests", event_id, "reject"]) => {
            reject_run_request(req, cyber, who, id, event_id).await
        }
        _ => not_found(),
    }
}

// ===========================================================================
// Harnesses
// ===========================================================================

fn list_harnesses(cyber: &CyberRuntime) -> Resp {
    let list: Vec<Value> = cyber
        .runs
        .harnesses()
        .iter()
        .map(|h| {
            json!({
                "id": h.id(),
                "label": h.label(),
                "ui": h.ui(),
                "max_concurrent": h.max_concurrent().max(1),
                "active": cyber.runs.active_for(h.id()),
            })
        })
        .collect();
    json_ok(&list)
}

async fn check_harness(
    req: Request<hyper::body::Incoming>,
    cyber: &CyberRuntime,
    id: &str,
) -> Resp {
    let request = match read_json_object(req).await {
        Ok(r) => r,
        Err(resp) => return *resp,
    };
    let runs = Arc::clone(&cyber.runs);
    let id = id.to_owned();
    let checked = tokio::task::spawn_blocking(move || {
        runs.harnesses()
            .iter()
            .find(|h| h.id() == id)
            .map(|h| h.check(&request))
    })
    .await;
    match checked {
        Ok(Some(Ok(result))) => json_ok(&result),
        Ok(Some(Err(message))) => bad_request(&message),
        Ok(None) => not_found(),
        Err(_) => internal_error("Could not run the check"),
    }
}

// ===========================================================================
// Runs
// ===========================================================================

fn list_runs(cyber: &CyberRuntime, who: &Who, query: &str) -> Resp {
    let harness = parse_query(query)
        .into_iter()
        .find(|(k, _)| k == "harness")
        .map(|(_, v)| v)
        .filter(|v| !v.is_empty());
    let runs: Vec<Value> = cyber
        .runs
        .list(harness.as_deref())
        .into_iter()
        .map(|run| as_seen_by(json!(run), who))
        .collect();
    json_ok(&runs)
}

async fn start_run(req: Request<hyper::body::Incoming>, cyber: &CyberRuntime, who: &Who) -> Resp {
    let mut request = match read_json_object(req).await {
        Ok(r) => r,
        Err(resp) => return *resp,
    };
    let filing = match extract_filing(&mut request, who, true) {
        Ok(f) => f,
        Err(resp) => return *resp,
    };
    if let Some(filing) = &filing
        && let Err(refusal) = cyber
            .ledger
            .check_filing(&filing.user_id, &filing.investigation, &filing.read)
            .await
    {
        return refusal_resp(refusal);
    }
    let runs = Arc::clone(&cyber.runs);
    let user = who.user_id().map(str::to_owned);
    let ledger_meta = filing
        .as_ref()
        .map(|f| (f.investigation.clone(), f.read.clone()));
    let started = tokio::task::spawn_blocking(move || {
        let owner = Owner {
            session: None,
            user_id: user.as_deref(),
            investigation: ledger_meta.as_ref().map(|(home, _)| home.as_str()),
            read: ledger_meta
                .as_ref()
                .map_or(&[], |(_, read)| read.as_slice()),
            request_event: None,
        };
        runs.start_as(&request, owner)
    })
    .await;
    match started {
        Ok(Ok(run)) => {
            if let Some(filing) = filing {
                let (ledger, started) = (Arc::clone(&cyber.ledger), run.clone());
                tokio::spawn(async move { ledger.run_started(&started, &filing.read).await });
            }
            json_status(StatusCode::CREATED, &run)
        }
        Ok(Err(e)) => run_error_resp(e),
        Err(_) => internal_error("Could not start the run"),
    }
}

fn get_run(cyber: &CyberRuntime, who: &Who, id: &str) -> Resp {
    match cyber.runs.get(id) {
        Ok(run) => json_ok(&as_seen_by(json!(run), who)),
        Err(e) => run_error_resp(e),
    }
}

fn run_output(cyber: &CyberRuntime, id: &str, query: &str) -> Resp {
    let offset = match parse_query(query).into_iter().find(|(k, _)| k == "offset") {
        None => None,
        Some((_, v)) if v.is_empty() => None,
        Some((_, v)) => match v.parse::<u64>() {
            Ok(n) => Some(n),
            Err(_) => return bad_request("offset must be a byte offset"),
        },
    };
    match cyber.runs.output_since(id, offset) {
        Ok(chunk) => {
            let mut resp = plain_text_untrusted(chunk.bytes);
            if let Ok(v) = HeaderValue::from_str(&chunk.start.to_string()) {
                resp.headers_mut()
                    .insert(HeaderName::from_static("x-glitch-output-start"), v);
            }
            if let Ok(v) = HeaderValue::from_str(&chunk.end.to_string()) {
                resp.headers_mut()
                    .insert(HeaderName::from_static("x-glitch-output-offset"), v);
            }
            resp
        }
        Err(e) => run_error_resp(e),
    }
}

fn run_files(cyber: &CyberRuntime, id: &str) -> Resp {
    match cyber.runs.files(id) {
        Ok(files) => json_ok(&files),
        Err(e) => run_error_resp(e),
    }
}

fn run_file(cyber: &CyberRuntime, id: &str, path_segs: &[&str]) -> Resp {
    let mut decoded = Vec::with_capacity(path_segs.len());
    for seg in path_segs {
        let Some(part) = url_decode_strict(seg) else {
            return not_found();
        };
        decoded.push(part);
    }
    let name = decoded.join("/");
    match cyber.runs.file(id, &name) {
        Ok(bytes) => plain_text_untrusted(bytes),
        Err(RunError::Invalid(message)) => json_error(StatusCode::PAYLOAD_TOO_LARGE, &message),
        Err(e) => run_error_resp(e),
    }
}

async fn cancel_run(
    req: Request<hyper::body::Incoming>,
    cyber: &CyberRuntime,
    who: &Who,
    id: &str,
) -> Resp {
    if let Err(resp) = read_optional_json_object(req).await {
        return *resp;
    }
    match cyber.runs.get(id) {
        Ok(run) if !may_drive(run.user_id.as_deref(), who) => return not_found(),
        Err(e) => return run_error_resp(e),
        Ok(_) => {}
    }
    match cyber.runs.cancel(id) {
        Ok(run) => json_ok(&run),
        Err(e) => run_error_resp(e),
    }
}

// ===========================================================================
// Terminals + hyper 1 WebSocket bridge
// ===========================================================================

async fn create_terminal(req: Request<hyper::body::Incoming>, cyber: &CyberRuntime) -> Resp {
    let request = match read_optional_json_object(req).await {
        Ok(r) => r,
        Err(resp) => return *resp,
    };
    let size = |key: &str, default: u16| {
        request
            .get(key)
            .and_then(Value::as_u64)
            .map_or(default, |v| u16::try_from(v).unwrap_or(0))
    };
    match cyber.terminals.create(size("cols", 120), size("rows", 32)) {
        Ok(view) => json_status(StatusCode::CREATED, &view),
        Err(message) => bad_request(&message),
    }
}

async fn close_terminal(
    req: Request<hyper::body::Incoming>,
    cyber: &CyberRuntime,
    id: &str,
) -> Resp {
    if let Err(resp) = read_optional_json_object(req).await {
        return *resp;
    }
    match cyber.terminals.close(id) {
        Some(view) => json_ok(&view),
        None => not_found(),
    }
}

fn terminal_socket(
    mut req: Request<hyper::body::Incoming>,
    cyber: &CyberRuntime,
    id: &str,
) -> Resp {
    let Some(terminal) = cyber.terminals.get(id) else {
        return not_found();
    };
    if !hyper_tungstenite::is_upgrade_request(&req) {
        return bad_request("WebSocket upgrade required");
    }
    let (response, websocket) = match hyper_tungstenite::upgrade(&mut req, None) {
        Ok(pair) => pair,
        Err(_) => return bad_request("WebSocket upgrade required"),
    };
    tokio::spawn(async move {
        bridge_terminal(websocket, terminal).await;
    });
    let (parts, body) = response.into_parts();
    Response::from_parts(parts, body.boxed())
}

async fn bridge_terminal(websocket: hyper_tungstenite::HyperWebsocket, terminal: Arc<Terminal>) {
    let Ok(socket) = websocket.await else {
        return;
    };
    let (mut sink, mut stream) = socket.split();
    let mut output = terminal.attach();
    let forward = tokio::spawn(async move {
        while let Some(chunk) = output.recv().await {
            let message = match chunk {
                Chunk::Data(data) => Message::Binary(data.into()),
                Chunk::End => {
                    let _ = sink.send(Message::Close(None)).await;
                    return;
                }
            };
            if sink.send(message).await.is_err() {
                return;
            }
        }
        let _ = sink.send(Message::Close(None)).await;
    });
    while let Some(Ok(message)) = stream.next().await {
        match message {
            Message::Binary(data) => terminal.write(&data),
            Message::Text(text) => {
                let Ok(control) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                match control.get("type").and_then(Value::as_str) {
                    Some("input") => {
                        if let Some(data) = control.get("data").and_then(Value::as_str) {
                            terminal.write(data.as_bytes());
                        }
                    }
                    Some("resize") => {
                        let dim = |k: &str| {
                            control
                                .get(k)
                                .and_then(Value::as_u64)
                                .and_then(|v| u16::try_from(v).ok())
                        };
                        if let (Some(cols), Some(rows)) = (dim("cols"), dim("rows")) {
                            terminal.resize(cols, rows);
                        }
                    }
                    _ => {}
                }
            }
            Message::Close(_) => break,
            Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => {}
        }
    }
    forward.abort();
}

// ===========================================================================
// Conversation <-> Investigation binding (operator only)
// ===========================================================================

/// The investigation this operator bound to a conversation, or `null`.
/// Another user's binding reads as unbound, as it does when a turn starts.
fn conversation_investigation(
    state: &HttpState,
    cyber: &CyberRuntime,
    who: &Who,
    chat_id: &str,
) -> Resp {
    if !safe_store_id(chat_id) {
        return not_found();
    }
    let Who::Operator { user_id } = who else {
        return not_found();
    };
    let investigation = cyber
        .chat_binding(chat_id, state.history.as_deref())
        .filter(|binding| &binding.user_id == user_id)
        .map(|binding| binding.investigation);
    json_ok(&json!({
        "conversation_id": chat_id,
        "investigation": investigation,
    }))
}

async fn bind_conversation_investigation(
    req: Request<hyper::body::Incoming>,
    state: &HttpState,
    cyber: &CyberRuntime,
    who: &Who,
    chat_id: &str,
) -> Resp {
    if !safe_store_id(chat_id) {
        return not_found();
    }
    let Who::Operator { user_id } = who else {
        return not_found();
    };
    let body = match read_json_object(req).await {
        Ok(b) => b,
        Err(resp) => return *resp,
    };
    if let Err(resp) = only_fields(&body, &["investigation"]) {
        return *resp;
    }
    let Some(investigation) = (match text_field(&body, "investigation") {
        Ok(v) => v.filter(|s| !s.is_empty()),
        Err(resp) => return *resp,
    }) else {
        return bad_request("investigation is required");
    };
    if let Err(refusal) = cyber
        .ledger
        .check_filing(user_id, &investigation, &[])
        .await
    {
        return refusal_resp(refusal);
    }
    cyber
        .bind_chat(chat_id, user_id, &investigation, state.history.as_deref())
        .await;
    json_ok(&json!({
        "conversation_id": chat_id,
        "investigation": investigation,
    }))
}

// ===========================================================================
// Investigations & Ledger (operator only)
// ===========================================================================

async fn list_investigations(cyber: &CyberRuntime, who: &Who) -> Resp {
    let (viewer, ledger) = match ledger_access(cyber, who) {
        Ok(found) => found,
        Err(resp) => return *resp,
    };
    reply(StatusCode::OK, ledger.list_investigations(&viewer).await)
}

async fn create_investigation(
    req: Request<hyper::body::Incoming>,
    cyber: &CyberRuntime,
    who: &Who,
) -> Resp {
    let (_, ledger) = match ledger_access(cyber, who) {
        Ok(found) => found,
        Err(resp) => return *resp,
    };
    let request = match read_json_object(req).await {
        Ok(r) => r,
        Err(resp) => return *resp,
    };
    let fields =
        only_fields(&request, &["title", "target_description", "program"]).and_then(|()| {
            Ok(NewInvestigation {
                title: text_field(&request, "title")?.unwrap_or_default(),
                target_description: text_field(&request, "target_description")?.unwrap_or_default(),
                program: text_field(&request, "program")?.filter(|p| !p.is_empty()),
            })
        });
    let new = match fields {
        Ok(n) => n,
        Err(resp) => return *resp,
    };
    let caller = match ledger_caller(who) {
        Ok(c) => c,
        Err(resp) => return *resp,
    };
    reply(
        StatusCode::CREATED,
        ledger.create_investigation(&caller, new).await,
    )
}

async fn show_investigation(cyber: &CyberRuntime, who: &Who, id: &str) -> Resp {
    let (viewer, ledger) = match ledger_access(cyber, who) {
        Ok(found) => found,
        Err(resp) => return *resp,
    };
    let shown = async {
        let view = ledger.investigation(&viewer, id).await?;
        let mirror = ledger.mirror_view(&viewer, id).await?;
        let mut value = serde_json::to_value(view)?;
        value["mirror"] = serde_json::to_value(mirror)?;
        Ok::<_, LedgerError>(value)
    };
    reply(StatusCode::OK, shown.await)
}

async fn delete_investigation(
    req: Request<hyper::body::Incoming>,
    cyber: &CyberRuntime,
    who: &Who,
    id: &str,
) -> Resp {
    let (_, ledger) = match ledger_access(cyber, who) {
        Ok(found) => found,
        Err(resp) => return *resp,
    };
    if let Err(resp) = read_optional_json_object(req).await {
        return *resp;
    }
    let caller = match ledger_caller(who) {
        Ok(c) => c,
        Err(resp) => return *resp,
    };
    reply(
        StatusCode::OK,
        ledger
            .delete_investigation(&caller, id)
            .await
            .map(|()| json!({"deleted": id})),
    )
}

fn query_u64(pairs: &[(String, String)], key: &str) -> RouteResult<Option<u64>> {
    match pairs.iter().find(|(k, _)| k == key) {
        None => Ok(None),
        Some((_, v)) if v.is_empty() => Ok(None),
        Some((_, v)) => v
            .parse::<u64>()
            .map(Some)
            .map_err(|_| err(bad_request(&format!("{key} must be an integer")))),
    }
}

fn query_u32(pairs: &[(String, String)], key: &str) -> RouteResult<Option<u32>> {
    match pairs.iter().find(|(k, _)| k == key) {
        None => Ok(None),
        Some((_, v)) if v.is_empty() => Ok(None),
        Some((_, v)) => v
            .parse::<u32>()
            .map(Some)
            .map_err(|_| err(bad_request(&format!("{key} must be an integer")))),
    }
}

async fn list_events(cyber: &CyberRuntime, who: &Who, id: &str, query: &str) -> Resp {
    let (viewer, ledger) = match ledger_access(cyber, who) {
        Ok(found) => found,
        Err(resp) => return *resp,
    };
    let pairs = parse_query(query);
    let after = match query_u64(&pairs, "after") {
        Ok(v) => v.unwrap_or(0),
        Err(resp) => return *resp,
    };
    let wait = match query_u64(&pairs, "wait") {
        Ok(v) => v.unwrap_or(0),
        Err(resp) => return *resp,
    };
    let limit = match query_u32(&pairs, "limit") {
        Ok(v) => v.unwrap_or(200).clamp(1, 200),
        Err(resp) => return *resp,
    };
    let events = if wait == 0 {
        ledger.events_after(&viewer, id, after, limit).await
    } else {
        ledger
            .wait_events(
                &viewer,
                id,
                after,
                limit,
                Duration::from_secs(wait.min(MAX_WAIT)),
            )
            .await
    };
    reply(
        StatusCode::OK,
        events.map(|events| json!({"events": events})),
    )
}

fn parse_draft(request: &Value) -> RouteResult<Draft> {
    only_fields(
        request,
        &[
            "kind",
            "body",
            "reply_to",
            "refs",
            "data",
            "idempotency_key",
        ],
    )?;
    let kind: EventKind = request
        .get("kind")
        .cloned()
        .and_then(|kind| serde_json::from_value(kind).ok())
        .ok_or_else(|| err(bad_request("Unknown kind")))?;
    match kind {
        EventKind::AgentAttached | EventKind::AgentDetached => {
            return Err(err(json_error(
                StatusCode::FORBIDDEN,
                "Attachments are made through Swarm",
            )));
        }
        EventKind::ReadGranted => {
            return Err(err(json_error(
                StatusCode::FORBIDDEN,
                "Read grants are made when a run starts",
            )));
        }
        EventKind::RunRequest | EventKind::RunRequestDecided => {
            return Err(err(json_error(
                StatusCode::FORBIDDEN,
                "Run requests are proposed by an attached analyst and decided through approve or reject",
            )));
        }
        _ => {}
    }
    let mut draft = Draft::new(kind, text_field(request, "body")?.unwrap_or_default());
    draft.thread = text_field(request, "reply_to")?.filter(|id| !id.is_empty());
    draft.idempotency_key = text_field(request, "idempotency_key")?.filter(|k| !k.is_empty());
    if let Some(refs) = request.get("refs").filter(|refs| !refs.is_null()) {
        draft.refs = serde_json::from_value::<Vec<Ref>>(refs.clone())
            .map_err(|_| err(bad_request("refs must be a list of {kind, id}")))?;
    }
    match request.get("data") {
        None | Some(Value::Null) => {}
        Some(data @ Value::Object(_)) => draft.data = data.clone(),
        Some(_) => return Err(err(bad_request("data must be an object"))),
    }
    Ok(draft)
}

async fn post_event(
    req: Request<hyper::body::Incoming>,
    cyber: &CyberRuntime,
    who: &Who,
    id: &str,
) -> Resp {
    let (_, ledger) = match ledger_access(cyber, who) {
        Ok(found) => found,
        Err(resp) => return *resp,
    };
    let request = match read_json_object(req).await {
        Ok(r) => r,
        Err(resp) => return *resp,
    };
    let draft = match parse_draft(&request) {
        Ok(d) => d,
        Err(resp) => return *resp,
    };
    let caller = match ledger_caller(who) {
        Ok(c) => c,
        Err(resp) => return *resp,
    };
    reply(StatusCode::CREATED, ledger.append(&caller, id, draft).await)
}

async fn get_event(cyber: &CyberRuntime, who: &Who, id: &str, event_id: &str) -> Resp {
    let (viewer, ledger) = match ledger_access(cyber, who) {
        Ok(found) => found,
        Err(resp) => return *resp,
    };
    match ledger.provenance(&viewer, event_id).await {
        Ok(provenance) if provenance.event.investigation() == id => json_ok(&provenance),
        Ok(_) => not_found(),
        Err(e) => refusal_resp(Refusal::from(e)),
    }
}

async fn get_thread(
    cyber: &CyberRuntime,
    who: &Who,
    id: &str,
    event_id: &str,
    query: &str,
) -> Resp {
    let (viewer, ledger) = match ledger_access(cyber, who) {
        Ok(found) => found,
        Err(resp) => return *resp,
    };
    let pairs = parse_query(query);
    let after = match query_u64(&pairs, "after") {
        Ok(v) => v.unwrap_or(0),
        Err(resp) => return *resp,
    };
    let limit = match query_u32(&pairs, "limit") {
        Ok(v) => v.unwrap_or(20).clamp(1, 200),
        Err(resp) => return *resp,
    };
    reply(
        StatusCode::OK,
        ledger
            .thread(&viewer, id, event_id, after, limit)
            .await
            .map(|events| json!({"events": events})),
    )
}

async fn list_findings(cyber: &CyberRuntime, who: &Who, id: &str) -> Resp {
    let (viewer, ledger) = match ledger_access(cyber, who) {
        Ok(found) => found,
        Err(resp) => return *resp,
    };
    reply(StatusCode::OK, ledger.findings(&viewer, id).await)
}

async fn list_targets(cyber: &CyberRuntime, who: &Who, id: &str) -> Resp {
    let (viewer, ledger) = match ledger_access(cyber, who) {
        Ok(found) => found,
        Err(resp) => return *resp,
    };
    reply(StatusCode::OK, ledger.targets(&viewer, id).await)
}

async fn get_target(cyber: &CyberRuntime, who: &Who, id: &str, target_id: &str) -> Resp {
    let (viewer, ledger) = match ledger_access(cyber, who) {
        Ok(found) => found,
        Err(resp) => return *resp,
    };
    reply(StatusCode::OK, ledger.target(&viewer, id, target_id).await)
}

async fn get_native_call(cyber: &CyberRuntime, who: &Who, id: &str, event_id: &str) -> Resp {
    let (viewer, _) = match ledger_access(cyber, who) {
        Ok(found) => found,
        Err(resp) => return *resp,
    };
    match cyber.ledger.native_call(&viewer, id, event_id).await {
        Ok(text) => plain_text_untrusted(text.into_bytes()),
        Err(refusal) => refusal_resp(refusal),
    }
}

async fn list_attachments(cyber: &CyberRuntime, who: &Who, id: &str) -> Resp {
    let (viewer, _) = match ledger_access(cyber, who) {
        Ok(found) => found,
        Err(resp) => return *resp,
    };
    match cyber.ledger.attachments(&viewer, id).await {
        Ok(list) => json_ok(&list),
        Err(refusal) => refusal_resp(refusal),
    }
}

async fn list_run_requests(cyber: &CyberRuntime, who: &Who, id: &str) -> Resp {
    let (viewer, _) = match ledger_access(cyber, who) {
        Ok(found) => found,
        Err(resp) => return *resp,
    };
    match cyber.ledger.run_requests(&viewer, id).await {
        Ok(requests) => json_ok(&json!({"requests": requests})),
        Err(refusal) => refusal_resp(refusal),
    }
}

async fn approve_run_request(
    req: Request<hyper::body::Incoming>,
    cyber: &CyberRuntime,
    who: &Who,
    id: &str,
    event_id: &str,
) -> Resp {
    if let Err(resp) = ledger_access(cyber, who) {
        return *resp;
    }
    let request = match read_optional_json_object(req).await {
        Ok(r) => r,
        Err(resp) => return *resp,
    };
    if let Err(resp) = only_fields(&request, &["engagement"]) {
        return *resp;
    }
    let engagement = match request.get("engagement") {
        None | Some(Value::Null) => None,
        Some(value @ Value::Object(_)) => Some(value.clone()),
        Some(_) => return bad_request("engagement must be an object"),
    };
    let Some(user) = who.user_id() else {
        return not_found();
    };
    match cyber
        .ledger
        .approve_run_request(user, id, event_id, engagement)
        .await
    {
        Ok((request, run)) => {
            let (ledger, started) = (Arc::clone(&cyber.ledger), run.clone());
            tokio::spawn(async move { ledger.run_started(&started, &[]).await });
            json_ok(&json!({"request": request, "run": run}))
        }
        Err(refusal) => refusal_resp(refusal),
    }
}

async fn reject_run_request(
    req: Request<hyper::body::Incoming>,
    cyber: &CyberRuntime,
    who: &Who,
    id: &str,
    event_id: &str,
) -> Resp {
    if let Err(resp) = ledger_access(cyber, who) {
        return *resp;
    }
    let request = match read_optional_json_object(req).await {
        Ok(r) => r,
        Err(resp) => return *resp,
    };
    if let Err(resp) = only_fields(&request, &[]) {
        return *resp;
    }
    let Some(user) = who.user_id() else {
        return not_found();
    };
    match cyber.ledger.reject_run_request(user, id, event_id).await {
        Ok(request) => json_ok(&json!({"request": request})),
        Err(refusal) => refusal_resp(refusal),
    }
}

fn target_key(text: &str) -> Result<TargetKey, String> {
    let (kind, value) = text
        .split_once(':')
        .and_then(|(kind, value)| TargetType::parse(kind).map(|kind| (kind, value)))
        .ok_or("target is type:value (site, domain, repository, product)")?;
    let value = match kind {
        TargetType::Product => match value.split_once('/') {
            Some((vendor, name)) => product_value(Some(vendor), name),
            None => product_value(None, value),
        },
        other => normalise(other, value),
    }?;
    Ok(TargetKey::new(kind, value))
}

fn build_search_query(query: &str) -> Result<SearchQuery, String> {
    let pairs = parse_query(query);
    let get = |k: &str| {
        pairs
            .iter()
            .find(|(key, _)| key == k)
            .map(|(_, v)| v.trim().to_owned())
            .filter(|v| !v.is_empty())
    };
    let q_text = get("q").unwrap_or_default();
    let mut sq = SearchQuery::new(&q_text);
    let limit = match get("limit") {
        Some(v) => v.parse::<u32>().map_err(|_| "limit must be an integer")?,
        None => 20,
    };
    sq.limit = limit.clamp(1, 200);
    sq.target = get("target").map(|t| target_key(&t)).transpose()?;
    sq.group = get("group")
        .map(|g| serde_json::from_value::<Group>(json!(g)).map_err(|_| "Unknown group"))
        .transpose()?;
    if let Some(kinds) = get("kind") {
        sq.kinds = kinds
            .split(',')
            .map(|kind| {
                serde_json::from_value::<EventKind>(json!(kind.trim())).map_err(|_| "Unknown kind")
            })
            .collect::<Result<_, _>>()?;
    }
    sq.actor_kind = get("actor");
    sq.status = get("status")
        .map(|s| FindingStatus::parse(&s).ok_or("Unknown status"))
        .transpose()?;
    sq.run_id = get("run");
    sq.since = get("since");
    sq.until = get("until");
    sq.include_proposed = match get("include_proposed").as_deref() {
        Some("false") => false,
        Some("true") | None => true,
        Some(_) => return Err("include_proposed must be true or false".into()),
    };
    sq.relevance = get("order").as_deref() == Some("relevance");
    sq.offset = match get("offset") {
        Some(v) => v.parse::<u32>().map_err(|_| "offset must be an integer")?,
        None => 0,
    };
    if let Some(cursor) = get("cursor") {
        let mut parts = cursor.rsplitn(3, ':');
        let (Some(seq), Some(epoch), Some(investigation)) =
            (parts.next(), parts.next(), parts.next())
        else {
            return Err("Unknown cursor".into());
        };
        sq.cursor = Some(Cursor {
            investigation: investigation.to_owned(),
            epoch: epoch.parse().map_err(|_| "Unknown cursor")?,
            seq: seq.parse().map_err(|_| "Unknown cursor")?,
        });
    }
    Ok(sq)
}

async fn search_ledger(cyber: &CyberRuntime, who: &Who, query: &str) -> Resp {
    let (viewer, ledger) = match ledger_access(cyber, who) {
        Ok(found) => found,
        Err(resp) => return *resp,
    };
    match build_search_query(query) {
        Ok(sq) => reply(StatusCode::OK, ledger.search(&viewer, &sq).await),
        Err(message) => bad_request(&message),
    }
}

async fn ledger_status(cyber: &CyberRuntime, who: &Who) -> Resp {
    let (viewer, _) = match ledger_access(cyber, who) {
        Ok(found) => found,
        Err(resp) => return *resp,
    };
    match cyber.ledger.status(&viewer).await {
        Ok(status) => json_ok(&status),
        Err(refusal) => refusal_resp(refusal),
    }
}

async fn override_ledger_gate(
    req: Request<hyper::body::Incoming>,
    cyber: &CyberRuntime,
    who: &Who,
) -> Resp {
    let (viewer, _) = match ledger_access(cyber, who) {
        Ok(found) => found,
        Err(resp) => return *resp,
    };
    let request = match read_json_object(req).await {
        Ok(r) => r,
        Err(resp) => return *resp,
    };
    if request.get("override") != Some(&Value::Bool(true))
        || request.as_object().is_some_and(|o| o.len() != 1)
    {
        return bad_request("Send {\"override\": true}");
    }
    let Some(user) = who.user_id() else {
        return not_found();
    };
    if let Err(refusal) = cyber.ledger.override_gate(user).await {
        return refusal_resp(refusal);
    }
    match cyber.ledger.status(&viewer).await {
        Ok(status) => json_ok(&status),
        Err(refusal) => refusal_resp(refusal),
    }
}

// ===========================================================================
// Swarm-only internal ledger routes: /internal/ledger/{mcp,attachments}
// ===========================================================================

async fn from_swarm(
    state: &HttpState,
    cyber: &CyberRuntime,
    peer: Option<SocketAddr>,
    headers: &HeaderMap,
) -> RouteResult<String> {
    let unauthorized = || err(json_error(StatusCode::UNAUTHORIZED, "Unauthorized"));
    let bearer_ok = has_verified_bearer(state, headers).await;
    if !cyber.peer_classifier.is_swarm(peer, bearer_ok) {
        return Err(unauthorized());
    }
    stamped(headers, USER_HEADER).ok_or_else(unauthorized)
}

async fn read_swarm_json(req: Request<hyper::body::Incoming>) -> RouteResult<Value> {
    let is_json = req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|t| t.trim().eq_ignore_ascii_case("application/json"));
    if !is_json {
        return Err(err(json_error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "Expected application/json",
        )));
    }
    let limited = http_body_util::Limited::new(req.into_body(), MAX_INTERNAL_BODY);
    let bytes = match limited.collect().await {
        Ok(c) => c.to_bytes(),
        Err(_) => return Err(err(bad_request("Invalid request"))),
    };
    serde_json::from_slice::<Value>(&bytes).map_err(|_| err(bad_request("Invalid request")))
}

fn rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

/// Dispatch Swarm-only routes under `/internal/ledger/*`.
pub(super) async fn dispatch_internal(
    req: Request<hyper::body::Incoming>,
    state: Arc<HttpState>,
    method: &Method,
    rest: &[&str],
    peer: Option<SocketAddr>,
) -> Resp {
    let Some(cyber) = state.cyber.clone() else {
        return not_found();
    };
    let resp = match (method, rest) {
        (&Method::POST, ["mcp"]) => internal_mcp(req, &state, &cyber, peer).await,
        (&Method::GET, ["mcp"]) => Response::builder()
            .status(StatusCode::METHOD_NOT_ALLOWED)
            .header(header::ALLOW, "POST")
            .body(boxed(Bytes::new()))
            .expect("valid 405 response"),
        (&Method::POST, ["attachments"]) => internal_attachments(req, &state, &cyber, peer).await,
        _ => method_not_allowed(),
    };
    with_no_store(resp)
}

async fn internal_mcp(
    req: Request<hyper::body::Incoming>,
    state: &HttpState,
    cyber: &CyberRuntime,
    peer: Option<SocketAddr>,
) -> Resp {
    let headers = req.headers().clone();
    let user = match from_swarm(state, cyber, peer, &headers).await {
        Ok(u) => u,
        Err(resp) => return *resp,
    };
    let Some(attachment_id) = stamped(&headers, ATTACHMENT_HEADER) else {
        return json_error(StatusCode::UNAUTHORIZED, "Unauthorized");
    };
    let request = match read_swarm_json(req).await {
        Ok(r) => r,
        Err(_) => {
            return json_status(
                StatusCode::BAD_REQUEST,
                &rpc_error(Value::Null, -32700, "Parse error"),
            );
        }
    };
    let role = stamped(&headers, ROLE_HEADER)
        .and_then(|role| AttachedRole::parse(&role))
        .unwrap_or(AttachedRole::Reviewer);
    let evidence = stamped(&headers, EVIDENCE_HEADER).as_deref() == Some("1");
    let (tools, principal) = match cyber
        .ledger
        .attachment(&user, &attachment_id, role, evidence)
        .await
    {
        Ok(found) => found,
        Err(refusal) => return refusal_resp(refusal),
    };
    let Value::Object(request) = request else {
        return json_status(
            StatusCode::BAD_REQUEST,
            &rpc_error(Value::Null, -32600, "One JSON-RPC request per POST"),
        );
    };
    let Some(id) = request.get("id").cloned() else {
        return Response::builder()
            .status(StatusCode::ACCEPTED)
            .body(boxed(Bytes::new()))
            .expect("valid 202 response");
    };
    let params = request.get("params").cloned().unwrap_or(Value::Null);
    let result = match request.get("method").and_then(Value::as_str) {
        Some("initialize") => {
            attached_initialize(params.get("protocolVersion").and_then(Value::as_str))
        }
        Some("ping") => json!({}),
        Some("tools/list") => tool_schemas(&principal),
        Some("tools/call") => {
            let name = params
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
            let called = if tools.ledger().rebuilding() {
                Err(ToolError::new(
                    503,
                    "The board index is being rebuilt; try again shortly",
                ))
            } else {
                tools.call(&principal, name, &arguments).await
            };
            match called {
                Ok(value) => json!({
                    "content": [{"type": "text", "text": value.to_string()}],
                    "structuredContent": value,
                    "isError": false,
                }),
                Err(failure) => json!({
                    "content": [{"type": "text", "text": failure.message}],
                    "structuredContent": {"error": failure},
                    "isError": true,
                }),
            }
        }
        _ => return json_ok(&rpc_error(id, -32601, "Method not found")),
    };
    json_ok(&json!({"jsonrpc": "2.0", "id": id, "result": result}))
}

fn expires_in(value: Option<&Value>) -> RouteResult<Duration> {
    let bad = || err(bad_request("expires_at must be a time"));
    let at = match value {
        Some(Value::Number(seconds)) => seconds
            .as_i64()
            .and_then(|s| chrono::DateTime::from_timestamp(s, 0))
            .ok_or_else(bad)?,
        Some(Value::String(text)) => chrono::DateTime::parse_from_rfc3339(text)
            .map(|at| at.with_timezone(&chrono::Utc))
            .map_err(|_| bad())?,
        _ => return Err(bad()),
    };
    (at - chrono::Utc::now())
        .to_std()
        .ok()
        .filter(|left| !left.is_zero())
        .map(|left| left.min(ATTACHMENT_MAX))
        .ok_or_else(|| err(bad_request("The attachment has already expired")))
}

async fn internal_attachments(
    req: Request<hyper::body::Incoming>,
    state: &HttpState,
    cyber: &CyberRuntime,
    peer: Option<SocketAddr>,
) -> Resp {
    let headers = req.headers().clone();
    let user = match from_swarm(state, cyber, peer, &headers).await {
        Ok(u) => u,
        Err(resp) => return *resp,
    };
    let request = match read_swarm_json(req).await {
        Ok(r) => r,
        Err(resp) => return *resp,
    };
    let ledger = match cyber.ledger.ledger() {
        Ok(l) => l,
        Err(refusal) => return refusal_resp(refusal),
    };
    let text = |key: &str| {
        request
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    if let Some(named) = request.get("user_id").filter(|v| !v.is_null())
        && named.as_str() != Some(user.as_str())
    {
        return bad_request("user_id is not the stamped user");
    }
    let (action, attachment_id, investigation) = (
        text("action"),
        text("attachment_id"),
        text("investigation_id"),
    );
    let caller = match Caller::operator(&user) {
        Ok(c) => c,
        Err(_) => return json_error(StatusCode::UNAUTHORIZED, "Unauthorized"),
    };
    match action.as_str() {
        "attach" => {
            let Some(role) = AttachedRole::parse(&text("role")) else {
                return bad_request("The role is reviewer or analyst");
            };
            let lifetime = match expires_in(request.get("expires_at")) {
                Ok(l) => l,
                Err(resp) => return *resp,
            };
            let attach = AttachRequest {
                attachment_id: attachment_id.clone(),
                role,
                evidence: request
                    .get("evidence")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                label: Some(text("label")).filter(|l| !l.trim().is_empty()),
                lifetime,
            };
            match ledger.attach(&caller, &investigation, attach).await {
                Ok(event) => json_status(
                    StatusCode::CREATED,
                    &json!({"attachment_id": attachment_id, "event": event.id}),
                ),
                Err(LedgerError::Conflict(message)) => {
                    match ledger.attachment(&user, &attachment_id).await {
                        Ok(existing) if existing.investigation == investigation => {
                            json_ok(&json!({"attachment_id": attachment_id, "event": Value::Null}))
                        }
                        _ => json_error(StatusCode::CONFLICT, &message),
                    }
                }
                Err(e) => refusal_resp(Refusal::from(e)),
            }
        }
        "detach" => reply(
            StatusCode::OK,
            ledger
                .detach(&caller, &investigation, &attachment_id)
                .await
                .map(|event| json!({"attachment_id": attachment_id, "event": event.id})),
        ),
        _ => bad_request("action is attach or detach"),
    }
}

// ===========================================================================
// /api/conversations/:id/turn — kick off an agent run.
//
// Returns 202 immediately; the agent's stream lands on the chat's
// `/events` SSE channel.  The /clear slash command is intercepted
// before the busy latch so it can rotate the transcript without
// running a turn.  POST /cancel feeds a CancellationToken stitched
// into the outer `tokio::select!` so cancellation aborts the run at
// the next await point — the persist hook has already checkpointed
// everything the agent committed.
// ===========================================================================

use std::net::SocketAddr;
use std::sync::Arc;

use base64::Engine;
use hyper::body::Bytes;
use hyper::{Request, Response, StatusCode};
use tokio_stream::StreamExt as _;
use tokio_util::sync::CancellationToken;

use crate::agent::rate_limiter::{Priority, RateLimitedHandle};
use crate::config::Settings;
use crate::controller::Output;
use crate::llm::stream::StreamEvent;
use crate::llm::{CompletionConfig, LlmClient};
use dyson_core::message::{ContentBlock, Message};

use super::super::output::SseOutput;
use super::super::responses::{
    Resp, bad_request, boxed, internal_error, json_error, json_ok, not_found, read_json_capped,
    service_unavailable,
};
use super::super::state::{ChatHandle, HttpState, RuntimeModelSelection};
use super::super::wire::{MAX_TURN_BODY, SseEvent, TurnBody};
use super::super::{AgentMode, ClientRegistry, build_agent_with_cyber};
use super::conversations::bump_to_front;

const PLACEHOLDER_TITLE: &str = "New conversation";
use crate::controller::WARMUP_PLACEHOLDER;

#[derive(Clone)]
struct ReadyTurnConfig {
    settings: Settings,
    provider_name: Option<String>,
}

impl ReadyTurnConfig {
    fn resolve_with_selection(
        state: &HttpState,
        selection: Option<&RuntimeModelSelection>,
    ) -> Result<Self, String> {
        let mut settings = state.settings_snapshot();
        let runtime;
        let selected = if let Some(selection) = selection {
            Some(selection.clone())
        } else {
            runtime = match state.runtime_model.lock() {
                Ok(g) => g.clone(),
                Err(p) => p.into_inner().clone(),
            };
            runtime
        };
        let provider_name = if let Some(selection) = selected {
            selection.apply_to_settings(&mut settings)?;
            Some(selection.provider().to_string())
        } else {
            crate::controller::active_provider_name(&settings)
        };

        reject_unready_agent_config(&settings, provider_name.as_deref())?;
        Ok(Self {
            settings,
            provider_name,
        })
    }

    fn client(
        &self,
        registry: &ClientRegistry,
    ) -> dyson_core::error::Result<RateLimitedHandle<Box<dyn LlmClient>>> {
        match self.provider_name.as_deref() {
            Some(provider) => registry.get(provider),
            None => Ok(registry.get_default()),
        }
    }
}

fn reject_unready_agent_config(
    settings: &Settings,
    provider_name: Option<&str>,
) -> Result<(), String> {
    let model = settings.agent.model.trim();
    if model.is_empty() {
        return Err("agent is not configured yet: no model is selected".to_string());
    }
    if model == WARMUP_PLACEHOLDER {
        return Err("agent is not configured yet: swarm warmup model is still active".to_string());
    }
    if provider_name.is_none() && !settings.providers.is_empty() {
        return Err("agent is not configured yet: no active provider is selected".to_string());
    }

    if let Some(provider_name) = provider_name {
        let pc = settings
            .providers
            .get(provider_name)
            .ok_or_else(|| format!("unknown provider '{provider_name}'"))?;
        if pc.api_key.expose() == WARMUP_PLACEHOLDER {
            return Err(format!(
                "agent is not configured yet: provider '{provider_name}' still has the swarm warmup API key"
            ));
        }
    }

    Ok(())
}

fn turn_model_selection(
    provider: Option<&str>,
    model: Option<&str>,
) -> Result<Option<RuntimeModelSelection>, String> {
    match (provider, model) {
        (Some(provider), Some(model)) => RuntimeModelSelection::new(provider, model).map(Some),
        (None, None) => Ok(None),
        _ => Err("provider and model must be supplied together".to_string()),
    }
}

fn queued_model_selection(
    turns: &[super::super::state::QueuedTurn],
) -> Option<RuntimeModelSelection> {
    turns.iter().rev().find_map(|t| {
        turn_model_selection(t.provider.as_deref(), t.model.as_deref())
            .ok()
            .flatten()
    })
}

fn apply_model_selection_to_agent(
    agent: &mut crate::agent::Agent,
    state: &HttpState,
    registry: &ClientRegistry,
    selection: &RuntimeModelSelection,
) -> Result<(), String> {
    let snapshot = state.settings_snapshot();
    let provider_cfg = snapshot
        .providers
        .get(selection.provider())
        .ok_or_else(|| format!("unknown provider '{}'", selection.provider()))?;
    let client = registry.get(selection.provider()).map_err(|e| {
        format!(
            "provider '{}' is not ready: {}",
            selection.provider(),
            e.sanitized_message()
        )
    })?;
    agent.swap_client(client, selection.model(), &provider_cfg.provider_type);
    Ok(())
}

fn reject_oversized_turn(req: &Request<hyper::body::Incoming>) -> Option<Resp> {
    let len = req
        .headers()
        .get("content-length")?
        .to_str()
        .ok()?
        .parse::<usize>()
        .ok()?;
    (len > MAX_TURN_BODY).then(|| {
        bad_request(&format!(
            "request body too large ({len} bytes; max {MAX_TURN_BODY})"
        ))
    })
}

fn decode_attachments(body: &TurnBody) -> Result<Vec<crate::media::Attachment>, String> {
    body.attachments
        .iter()
        .map(|attachment| {
            base64::engine::general_purpose::STANDARD
                .decode(attachment.data_base64.as_bytes())
                .map(|data| crate::media::Attachment {
                    data,
                    mime_type: attachment.mime_type.clone(),
                    file_name: attachment.name.clone(),
                })
                .map_err(|error| {
                    format!(
                        "attachment '{}' base64 decode failed: {error}",
                        attachment.name.as_deref().unwrap_or("<unnamed>")
                    )
                })
        })
        .collect()
}

async fn clear_chat(state: &HttpState, handle: &ChatHandle, id: &str) -> Resp {
    if let Some(agent) = handle.agent.lock().await.as_mut() {
        agent.clear();
    }
    if let Ok(mut titles) = state.titles.lock() {
        titles.remove(id);
    }
    handle.set_title(PLACEHOLDER_TITLE.to_string());
    if let Some(history) = state.history.as_ref()
        && let Err(error) = clear_chat_history(history.as_ref(), id)
    {
        return bad_request(&error.sanitized_message());
    }
    handle.clear_queued().await;
    handle.emit(SseEvent::Title {
        title: PLACEHOLDER_TITLE.to_string(),
    });
    handle.emit(SseEvent::Done);
    handle.reset_replay();
    json_ok(&serde_json::json!({ "ok": true, "cleared": true }))
}

fn clear_chat_history(
    history: &dyn dyson_persistence::ChatHistory,
    id: &str,
) -> dyson_core::error::Result<()> {
    crate::agent::continuation::RunCheckpoint::cancel(history, id)?;
    if let Err(error) = history.rotate(id) {
        tracing::warn!(error = %error, chat_id = %id, "failed to rotate chat history");
    }
    if let Err(error) = history.remove_title(id) {
        tracing::warn!(error = %error, chat_id = %id, "failed to remove chat title");
    }
    if let Err(error) = history.save(id, &[]) {
        tracing::warn!(error = %error, chat_id = %id, "failed to seed empty chat after rotate");
    }
    Ok(())
}

async fn enqueue_turn(handle: &ChatHandle, body: TurnBody) -> Resp {
    let queued = super::super::state::QueuedTurn {
        prompt: body.prompt,
        provider: body.provider,
        model: body.model,
        queue_mode: body.queue_mode,
        attachments: body
            .attachments
            .into_iter()
            .map(|attachment| super::super::state::QueuedAttachment {
                mime_type: attachment.mime_type,
                name: attachment.name,
                data_base64: attachment.data_base64,
            })
            .collect(),
    };
    match handle.enqueue_turn(queued).await {
        super::super::state::EnqueueResult::Queued { position } => {
            json_ok(&serde_json::json!({"ok": true, "queued": true, "position": position}))
        }
        super::super::state::EnqueueResult::Full => Response::builder()
            .status(StatusCode::CONFLICT)
            .header("Content-Type", "application/json")
            .body(boxed(Bytes::from_static(
                br#"{"error":"chat queue is full"}"#,
            )))
            .unwrap(),
    }
}

pub(super) async fn post(
    req: Request<hyper::body::Incoming>,
    state: Arc<HttpState>,
    id: &str,
    peer: Option<SocketAddr>,
) -> Resp {
    // Reject oversized bodies before buffering — a 100MB upload would
    // pin a request worker and waste memory.
    if let Some(response) = reject_oversized_turn(&req) {
        return response;
    }
    let headers = req.headers().clone();
    let body: TurnBody = match read_json_capped(req, MAX_TURN_BODY).await {
        Ok(b) => b,
        Err(e) => return bad_request(&e),
    };
    if state.cyber_enabled()
        && let Some(ref provider) = body.provider
        && provider != "openrouter"
    {
        return json_error(
            StatusCode::FORBIDDEN,
            "switching to a non-Swarm provider is disabled in cyber mode",
        );
    }
    let who = super::cyber::identify_caller(&state, peer, &headers).await;
    if body.attachments.is_empty()
        && let Some(store) = &state.history
    {
        match crate::agent::continuation::resume_command(store.as_ref(), id, &body.prompt) {
            Ok(Some((run_id, answer))) => {
                if state.cyber_enabled()
                    && let Ok(Some(record)) =
                        crate::agent::continuation::RunCheckpoint::load(store.as_ref(), id)
                    && matches!(
                        &record.cursor.state,
                        crate::agent::continuation::RunState::WaitingForInput { request }
                            if request.cyber_approval.is_some()
                    )
                    && !matches!(who, dyson_cyber::operator::Who::Operator { .. })
                {
                    return json_error(
                        StatusCode::FORBIDDEN,
                        "only an authenticated operator may approve or decline a live-target scan",
                    );
                }
                return resume_with_caller(
                    state,
                    id,
                    super::runs::ResumeRequest { run_id, answer },
                    who,
                )
                .await;
            }
            Err(error) => return bad_request(&error.sanitized_message()),
            Ok(None) => {}
        }
    }
    dispatch(body, state, id, None, who).await
}

pub(super) async fn resume_with_caller(
    state: Arc<HttpState>,
    id: &str,
    resume: super::runs::ResumeRequest,
    who: dyson_cyber::operator::Who,
) -> Resp {
    super::conversations::existing_requested_chat(&state, id, None).await;
    let body = TurnBody {
        prompt: String::new(),
        attachments: vec![],
        provider: None,
        model: None,
        queue_mode: None,
        investigation: None,
    };
    dispatch(body, state, id, Some(resume), who).await
}

fn check_cyber_resume_approval(
    state: &HttpState,
    id: &str,
    who: &dyson_cyber::operator::Who,
) -> Option<Resp> {
    if state.cyber_enabled()
        && !matches!(who, dyson_cyber::operator::Who::Operator { .. })
        && let Some(store) = &state.history
        && let Ok(Some(record)) =
            crate::agent::continuation::RunCheckpoint::load(store.as_ref(), id)
        && matches!(
            &record.cursor.state,
            crate::agent::continuation::RunState::WaitingForInput { request }
                if request.cyber_approval.is_some()
        )
    {
        return Some(json_error(
            StatusCode::FORBIDDEN,
            "only an authenticated operator may approve or decline a live-target scan",
        ));
    }
    None
}

async fn bind_turn_investigation(
    state: &HttpState,
    id: &str,
    investigation: Option<&str>,
    who: &dyson_cyber::operator::Who,
) -> Option<Resp> {
    let cyber = state.cyber.as_ref()?;
    let inv = investigation.map(str::trim).filter(|inv| !inv.is_empty())?;
    let dyson_cyber::operator::Who::Operator { user_id } = who else {
        return Some(not_found());
    };
    if let Err(refusal) = cyber.ledger.check_filing(user_id, inv, &[]).await {
        let status =
            StatusCode::from_u16(refusal.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        return Some(json_error(status, &refusal.message));
    }
    cyber
        .bind_chat(id, user_id, inv, state.history.as_deref())
        .await;
    None
}

fn preflight_continuation(
    history: Option<&dyn dyson_persistence::ChatHistory>,
    id: &str,
    resume: Option<&super::runs::ResumeRequest>,
) -> dyson_core::error::Result<()> {
    use crate::agent::continuation::{RunCheckpoint, RunState};
    let record = history
        .map(|h| RunCheckpoint::load(h, id))
        .transpose()?
        .flatten();
    match (record, resume) {
        (Some(record), Some(request)) => {
            record.validate_resume(&request.run_id, request.answer.as_ref())
        }
        (None, Some(_)) => Err(dyson_core::error::DysonError::Llm(
            "no saved run to resume".into(),
        )),
        (Some(record), None) if !matches!(record.cursor.state, RunState::Finished { .. }) => {
            Err(dyson_core::error::DysonError::Llm(
                "resume or cancel the unfinished run before starting another turn".into(),
            ))
        }
        _ => Ok(()),
    }
}

fn accept_resume_answer(
    history: Option<&dyn dyson_persistence::ChatHistory>,
    id: &str,
    answer: &crate::agent::continuation::HumanAnswer,
) -> dyson_core::error::Result<()> {
    let store = history
        .ok_or_else(|| dyson_core::error::DysonError::Llm("durable history is required".into()))?;
    let mut record = crate::agent::continuation::RunCheckpoint::load(store, id)?
        .ok_or_else(|| dyson_core::error::DysonError::Llm("missing continuation".into()))?;
    record.accept_answer(store, id, answer)
}

struct ResolvedTurnProvider {
    settings: Settings,
    client: RateLimitedHandle<Box<dyn LlmClient>>,
}

fn resolve_turn_provider_client(
    state: &HttpState,
    id: &str,
    requested_model: Option<&RuntimeModelSelection>,
) -> Result<ResolvedTurnProvider, Box<Resp>> {
    let turn_config = ReadyTurnConfig::resolve_with_selection(state, requested_model)
        .map_err(|e| Box::new(service_unavailable(&e)))?;
    let client = turn_config.client(&state.registry).map_err(|e| {
        tracing::warn!(error = %e, chat_id = %id, "turn provider is not ready");
        Box::new(service_unavailable(&format!(
            "agent provider is not ready: {}",
            e.sanitized_message()
        )))
    })?;
    Ok(ResolvedTurnProvider {
        settings: turn_config.settings,
        client,
    })
}

async fn prepare_accepted_turn_checkpoint(
    handle: &Arc<ChatHandle>,
    history: Option<&Arc<dyn dyson_persistence::ChatHistory>>,
    id: &str,
    prompt: &str,
    attachments: &[crate::media::Attachment],
    is_resume: bool,
) -> Result<(Message, bool), Box<Resp>> {
    let checkpoint_message = accepted_turn_checkpoint_message(prompt, attachments);
    let checkpoint_saved = if is_resume {
        false
    } else {
        match checkpoint_accepted_turn(handle, history, id, &checkpoint_message).await {
            Ok(saved) => saved,
            Err(e) => {
                tracing::warn!(error = %e, chat_id = %id, "failed to checkpoint accepted user turn");
                return Err(Box::new(internal_error("failed to persist accepted turn")));
            }
        }
    };
    Ok((checkpoint_message, checkpoint_saved))
}

async fn dispatch(
    body: TurnBody,
    state: Arc<HttpState>,
    id: &str,
    resume: Option<super::runs::ResumeRequest>,
    who: dyson_cyber::operator::Who,
) -> Resp {
    // Every resume passes through here, whichever route it came in on: an
    // engagement-boundary approval is the operator's alone to answer.
    if resume.is_some()
        && let Some(resp) = check_cyber_resume_approval(&state, id, &who)
    {
        return resp;
    }
    if let Some(resp) =
        bind_turn_investigation(&state, id, body.investigation.as_deref(), &who).await
    {
        return resp;
    }
    let requested_model =
        match turn_model_selection(body.provider.as_deref(), body.model.as_deref()) {
            Ok(selection) => selection,
            Err(e) => return bad_request(&e),
        };

    // Decode attachments up front so a malformed base64 fails the
    // request before we kick off the agent (clean rejection > orphan
    // SSE done event).
    let decoded = match decode_attachments(&body) {
        Ok(attachments) => attachments,
        Err(error) => return bad_request(&error),
    };

    let handle = match state.chats.lock().await.get(id).cloned() {
        Some(h) => h,
        None => return not_found(),
    };
    // Turn activity — resets the idle clock used by agent eviction.
    handle.touch();

    if state.is_quiesced() {
        return service_unavailable("instance is quiesced for maintenance");
    }

    // Intercept `/clear` before the busy latch + spawn path.  Without
    // this, the slash command listed in data.js would land at the LLM
    // as a plain prompt and nothing on disk would rotate.  Telegram's
    // `handle_per_chat_command` does the same thing via
    // `execute_agent_command` → `chat_store.rotate`.  Other slash
    // commands (`/compact`, `/model`) require an LLM call or have
    // dedicated endpoints, so they continue to fall through.
    if body.prompt.trim() == "/clear" && decoded.is_empty() {
        return clear_chat(&state, &handle, id).await;
    }

    if handle.busy.swap(true, std::sync::atomic::Ordering::SeqCst) {
        if resume.is_some() {
            return bad_request("run is already active");
        }
        // Already running a turn for this chat — try to enqueue the
        // new POST instead of rejecting it.  When the in-flight turn
        // ends, the spawned task drains the queue and runs one more
        // coalesced agent.run(); if more arrive during that run, they
        // queue again and the loop repeats.  Persisted to disk so a
        // restart mid-turn doesn't drop messages the user typed.
        return enqueue_turn(&handle, body).await;
    }
    // Reject replacing a saved continuation before touching its transcript.
    if let Err(error) = preflight_continuation(state.history.as_deref(), id, resume.as_ref()) {
        handle
            .busy
            .store(false, std::sync::atomic::Ordering::SeqCst);
        return bad_request(&error.sanitized_message());
    }
    if state.is_quiesced() {
        handle
            .busy
            .store(false, std::sync::atomic::Ordering::SeqCst);
        return service_unavailable("instance is quiesced for maintenance");
    }

    let prompt = body.prompt;
    let attachments = decoded;

    let direct_settings = state.settings_snapshot();
    if crate::controller::slash::should_handle_without_llm(&direct_settings, &prompt) {
        spawn_direct_slash_turn(
            Arc::clone(&state),
            Arc::clone(&handle),
            id.to_string(),
            direct_settings,
            prompt,
            !attachments.is_empty(),
        );
        return accepted_turn_response();
    }

    let registry = Arc::clone(&state.registry);
    let ResolvedTurnProvider { settings, client } =
        match resolve_turn_provider_client(&state, id, requested_model.as_ref()) {
            Ok(resolved) => resolved,
            Err(resp) => {
                handle
                    .busy
                    .store(false, std::sync::atomic::Ordering::SeqCst);
                return *resp;
            }
        };

    let history = state.history.clone();

    if let Some(request) = &resume
        && let Some(answer) = &request.answer
        && let Err(error) = accept_resume_answer(history.as_deref(), id, answer)
    {
        handle
            .busy
            .store(false, std::sync::atomic::Ordering::SeqCst);
        return bad_request(&error.sanitized_message());
    }

    let (checkpoint_message, checkpoint_saved) = match prepare_accepted_turn_checkpoint(
        &handle,
        history.as_ref(),
        id,
        &prompt,
        &attachments,
        resume.is_some(),
    )
    .await
    {
        Ok(checkpoint) => checkpoint,
        Err(resp) => {
            handle
                .busy
                .store(false, std::sync::atomic::Ordering::SeqCst);
            return *resp;
        }
    };

    // Set up cancellation only after configuration and the accepted-turn
    // checkpoint are ready.  A warmup or persistence failure should return
    // before installing per-turn state.
    let cancel = CancellationToken::new();
    *handle.cancel.lock().await = Some(cancel.clone());

    let should_title = title_needs_generation(&handle.title()) && !prompt.trim().is_empty();
    let chat_handle = Arc::clone(&handle);
    let chat_id = id.to_string();
    let state_for_task = Arc::clone(&state);
    let files = Arc::clone(&state.files);
    let file_id = Arc::clone(&state.file_id);
    let artefacts = Arc::clone(&state.artefacts);
    let artefact_id = Arc::clone(&state.artefact_id);
    let data_dir = state.data_dir.clone();
    let artefact_reader = super::super::artefact_access::HttpArtefactReader::new(
        Arc::clone(&artefacts),
        data_dir.clone(),
    );
    let ingest = Arc::clone(&state.ingest);
    let export = Arc::clone(&state.export);

    if should_title {
        let title_client = client.clone().with_priority(Priority::Background);
        spawn_title_generation(
            Arc::clone(&state),
            Arc::clone(&handle),
            id.to_string(),
            prompt.clone(),
            settings.agent.model.clone(),
            title_client,
        );
    }

    let cyber_user_id = who.user_id().map(str::to_owned);
    let cyber_investigation = state.cyber.as_ref().and_then(|cyber| {
        let user = cyber_user_id.as_deref()?;
        let binding = cyber.chat_binding(id, history.as_deref())?;
        (binding.user_id == user).then_some(binding.investigation)
    });
    let cyber_runtime = state.cyber.clone();

    tokio::spawn(async move {
        tracing::info!(chat_id = %chat_id, "TURN_WORKER: spawned");
        let mut output = SseOutput {
            chat_id: chat_id.clone(),
            tx: chat_handle.events.clone(),
            replay: Arc::clone(&chat_handle.replay),
            files,
            next_file_id: file_id,
            artefacts,
            next_artefact_id: artefact_id,
            data_dir,
            pending: Some(Arc::clone(&chat_handle)),
            current_tool_use_id: None,
            ingest,
            export,
        };

        // Lazily build the agent on first use.  If a transcript exists
        // on disk for this chat_id, replay it into the agent so context
        // carries across sessions.
        tracing::info!(chat_id = %chat_id, "TURN_WORKER: acquiring agent lock");
        let mut guard = chat_handle.agent.lock().await;
        tracing::info!(chat_id = %chat_id, "TURN_WORKER: agent lock acquired");
        let mut loaded_checkpoint_tail = false;
        if guard.is_none() {
            tracing::info!(chat_id = %chat_id, "TURN_WORKER: agent is None — calling build_agent");
            match build_agent_with_cyber(
                &settings,
                None,
                AgentMode::Private,
                client.clone(),
                &registry,
                None,
                cyber_runtime.clone(),
            )
            .await
            {
                Ok(mut a) => {
                    tracing::info!(chat_id = %chat_id, "TURN_WORKER: build_agent OK");
                    if let Some(h) = history.as_ref() {
                        match h.load(&chat_id) {
                            Ok(msgs) if !msgs.is_empty() => {
                                loaded_checkpoint_tail = checkpoint_saved
                                    && msgs
                                        .last()
                                        .is_some_and(|m| same_message(m, &checkpoint_message));
                                a.set_messages(msgs);
                            }
                            _ => {}
                        }
                    }
                    *guard = Some(a);
                    // Watch BOTH dyson.json and the workspace.  dyson.json
                    // catches swarm's runtime `/api/admin/configure`
                    // patches (proxy_token / proxy_base / models); the
                    // workspace catches dream-driven skill writes and
                    // manual edits to MEMORY.md / SOUL.md.  Without
                    // dyson.json in the per-chat watch set, the cached
                    // agent kept its first-turn `warmup-placeholder`
                    // client for the lifetime of the chat — every
                    // subsequent turn 401'd against the warmup default.
                    // Mirrors what `check_and_reload_agent` does for the
                    // terminal controller.
                    let workspace_path = crate::workspace::FilesystemWorkspace::resolve_path(Some(
                        settings.workspace.connection_string.expose(),
                    ));
                    let config_path = crate::controller::resolve_config_path_for_runtime(None);
                    *chat_handle.reloader.lock().await =
                        Some(crate::config::hot_reload::HotReloader::new(
                            config_path.as_deref(),
                            workspace_path.as_deref(),
                        ));
                }
                Err(e) => {
                    tracing::warn!(error = %e, chat_id = %chat_id, "agent build failed");
                    chat_handle.emit(SseEvent::LlmError {
                        message: format!("agent build failed: {}", e.sanitized_message()),
                    });
                    chat_handle.emit(SseEvent::Done);
                    // Wipe the per-turn replay ring before releasing
                    // busy so a fresh EventSource opening for the next
                    // attempt doesn't replay this aborted turn's
                    // events into the new agent placeholder.
                    chat_handle.reset_replay();
                    chat_handle
                        .busy
                        .store(false, std::sync::atomic::Ordering::SeqCst);
                    return;
                }
            }
        } else {
            // Hot-reload: if dyson.json (swarm's `/api/admin/configure`
            // patch — proxy_token / proxy_base / models) or workspace
            // files (skills written by SelfImprovementDream, manual
            // edits to MEMORY.md / SOUL.md) changed since the last turn
            // for this chat, rebuild the cached agent so the new config
            // takes effect.  Without watching dyson.json the cached
            // agent pins its first-turn client (the registry's
            // `warmup-placeholder` stub for a freshly-restored sandbox)
            // for the lifetime of the chat.  Mirrors what
            // `check_and_reload_agent` does for the terminal controller.
            let changed = match chat_handle.reloader.lock().await.as_mut() {
                Some(r) => match r.check().await {
                    Ok((c, _)) => c,
                    Err(e) => {
                        tracing::warn!(error = %e, chat_id = %chat_id, "config/workspace reload check failed");
                        false
                    }
                },
                None => false,
            };
            if changed {
                let messages = guard
                    .as_ref()
                    .map(|a| a.messages().to_vec())
                    .unwrap_or_default();
                match build_agent_with_cyber(
                    &settings,
                    None,
                    AgentMode::Private,
                    client.clone(),
                    &registry,
                    None,
                    cyber_runtime.clone(),
                )
                .await
                {
                    Ok(mut a) => {
                        a.set_messages(messages);
                        *guard = Some(a);
                        tracing::info!(chat_id = %chat_id, "agent rebuilt: dyson.json or workspace changed");
                    }
                    Err(e) => {
                        // Keep the previous agent — a partial failure
                        // shouldn't take the chat down.  The next turn
                        // will retry the rebuild if the watcher still
                        // sees a delta.
                        tracing::warn!(error = %e, chat_id = %chat_id, "agent rebuild after config/workspace change failed; reusing previous agent");
                    }
                }
            }
        }
        tracing::info!(chat_id = %chat_id, "TURN_WORKER: agent ready, wiring run");
        let agent = guard.as_mut().expect("agent built or kept above");
        agent.set_artefact_reader(Arc::new(artefact_reader), chat_id.clone());
        if loaded_checkpoint_tail {
            drop_checkpoint_tail(agent, &checkpoint_message);
        }
        // The agent polls `cancellation.is_cancelled()` at iteration
        // boundaries, which is fine for /stop between tool calls but
        // useless during a long LLM stream or a multi-second tool.
        // Keep a separate clone of the token so the outer `select!`
        // below can tear the whole run down when the user clicks
        // cancel — the agent future drops at its next await point,
        // which cancels in-flight HTTP requests, tool processes, and
        // streaming reads cooperatively.
        let cancel_for_select = cancel.clone();
        agent.set_cancellation_token(cancel);
        // Wire the chat-scoped activity handle so the Activity tab
        // shows running subagents for this chat.  Rebound on every
        // turn (cheap Arc clone) because the agent is cached and
        // re-used, but handle binding carries chat_id which we only
        // know at this dispatch site.
        agent.set_activity_handle(state.activity.handle_for(&chat_id));
        // Wire the subagent UI events bus so nested tool calls inside
        // any subagent for this turn surface live in the right rail.
        // Cloning the chat's broadcast Sender is cheap (it's Arc-y).
        // The bus is also paired with the chat's replay ring: nested
        // `checkpoint` events get persisted there so a mid-subagent
        // reload (`/api/conversations/:id/events` with `Last-Event-ID`)
        // replays the stage / run-id / findings lines the page lost
        // when the SSE socket dropped.  See `SubagentEventBus::checkpoint`.
        agent.set_subagent_events(
            super::super::SubagentEventBus::new(chat_handle.events.clone())
                .with_replay_ring(Arc::clone(&chat_handle.replay)),
        );
        // Best-effort checkpoint the transcript after message pushes.
        // `schedule()` is intentionally non-blocking and latest-wins so
        // long histories don't re-serialize synchronously on the async
        // runtime for every committed message.  Durable safe-points use
        // `checkpoint()` below before `Done`/busy release.
        //
        // The hook goes through a CoalescingPersister: rapid pushes
        // coalesce latest-wins and the serialize+write runs on the
        // blocking pool, so a long history doesn't re-serialize
        // synchronously on the runtime for every message (O(n²) per
        // turn).  The end-of-turn `checkpoint()` below guarantees the
        // final state is on disk before `Done` is emitted.
        if let Some(store) = &history {
            agent.set_chat_history(Arc::clone(store), chat_id.clone());
        }
        agent.set_cyber_turn_context(cyber_user_id.clone(), cyber_investigation.clone());
        let persister = history
            .as_ref()
            .map(|h| dyson_persistence::CoalescingPersister::new(Arc::clone(h), chat_id.clone()));
        if let Some(p) = persister.clone() {
            agent.set_persist_hook(std::sync::Arc::new(move |messages| {
                p.schedule(messages.to_vec());
            }));
        }

        // Branch on attachments: with attachments, dispatch through
        // run_with_attachments so images/audio/PDF are resolved into
        // multimodal ContentBlocks (same path Telegram takes).
        //
        // Wrap in `tokio::select!` so POST /cancel aborts the run at
        // the next await point instead of waiting for the current LLM
        // stream / tool call to finish on its own.  The durable checkpoint
        // after the select persists the state that survived the abort.
        //
        // After the initial run we drain any POSTs that arrived while
        // busy and run them as one coalesced sub-turn; if more arrive
        // during that drain run they queue again and the loop repeats.
        // Cancellation aborts the current sub-turn and exits the loop —
        // the queue stays persisted so the next POST or restart picks
        // it up.
        let mut resume = resume;
        let mut next_prompt = prompt;
        let mut next_attachments = attachments;
        loop {
            let mut suspended = false;
            let result = tokio::select! {
                biased;
                _ = cancel_for_select.cancelled() => {
                    tracing::info!(chat_id = %chat_id, "turn aborted by cancel request");
                    chat_handle.emit(SseEvent::LlmError {
                        message: "cancelled".to_string(),
                    });
                    Ok(String::new())
                }
                r = async {
                    if let Some(request) = resume.take() {
                        let outcome = agent.resume_detailed(&request.run_id, request.answer, &mut output).await?;
                        suspended = matches!(outcome.status, dyson_harness::protocol::RunStatus::Paused | dyson_harness::protocol::RunStatus::WaitingForInput);
                        let text = outcome.final_text.clone();
                        chat_handle.emit(SseEvent::RunOutcome { outcome });
                        return Ok(text);
                    }
                    if let Some(text) = maybe_execute_slash_turn(
                        agent,
                        &mut output,
                        &settings,
                        &next_prompt,
                        &next_attachments,
                    ).await? {
                        Ok(text)
                    } else {
                        tracing::info!(chat_id = %chat_id, prompt_len = next_prompt.len(), atts = next_attachments.len(), "TURN_WORKER: calling agent.run");
                        let r = if next_attachments.is_empty() {
                            agent.run_detailed(&next_prompt, &mut output).await
                        } else {
                            let atts = std::mem::take(&mut next_attachments);
                            agent.run_with_attachments_detailed(&next_prompt, atts, &mut output).await
                        };
                        tracing::info!(chat_id = %chat_id, ok = r.is_ok(), "TURN_WORKER: agent.run returned");
                        r.map(|outcome| {
                            suspended = matches!(outcome.status, dyson_harness::protocol::RunStatus::Paused | dyson_harness::protocol::RunStatus::WaitingForInput);
                            let text = outcome.final_text.clone();
                            chat_handle.emit(SseEvent::RunOutcome { outcome });
                            text
                        })
                    }
                } => r,
            };
            match result {
                Ok(_) => {}
                Err(e) => {
                    // Full Display goes to the operator log; the SSE wire
                    // gets the sanitised form so cross-tenant deployments
                    // don't leak filesystem paths or upstream URLs.
                    tracing::warn!(error = %e, chat_id = %chat_id, "turn failed");
                    chat_handle.emit(SseEvent::LlmError {
                        message: e.sanitized_message(),
                    });
                }
            }

            // Persist the conversation to disk after every (sub-)turn.
            // Canonical save point — controllers/telegram does the same.
            // Scheduled through the same coalescing writer as the persist
            // hook and flushed so the transcript is guaranteed current
            // before `Done` is emitted (and before `busy` is released).
            if let Some(p) = persister.as_ref() {
                p.checkpoint(agent.messages().to_vec()).await;
            }

            chat_handle.emit(SseEvent::Done);
            // Wipe the per-turn replay ring before either looping or
            // releasing busy so a fresh EventSource opening for the
            // *next* turn doesn't replay this turn's events into the
            // new agent placeholder.  See
            // sse_fresh_connect_after_turn_end_does_not_replay_stale_events.
            chat_handle.reset_replay();

            // Cancellation: stop draining; leave the queue alone for
            // the next POST or restart to pick up.
            if cancel_for_select.is_cancelled() {
                if let Some(store) = history.as_ref()
                    && let Err(error) =
                        crate::agent::continuation::RunCheckpoint::cancel(store.as_ref(), &chat_id)
                {
                    tracing::warn!(%error, "failed to cancel saved run");
                }
                break;
            }
            if suspended {
                break;
            }

            // Drain anything that queued up during the run we just
            // finished; coalesce into one prompt and loop.
            let drained = chat_handle.drain_queued_turns().await;
            if drained.is_empty() {
                break;
            }
            if let Some(selection) = queued_model_selection(&drained)
                && let Err(e) =
                    apply_model_selection_to_agent(agent, &state_for_task, &registry, &selection)
            {
                tracing::warn!(error = %e, chat_id = %chat_id, "queued model switch failed");
                chat_handle.emit(SseEvent::LlmError { message: e });
            }
            let (combined_prompt, combined_attachments) = coalesce_queued(drained);
            next_prompt = combined_prompt;
            next_attachments = combined_attachments;
        }

        // Mark end-of-turn activity so a long turn doesn't count
        // against the idle-eviction clock.
        chat_handle.touch();
        chat_handle
            .busy
            .store(false, std::sync::atomic::Ordering::SeqCst);

        // Bump this chat to the top of the sidebar list — most-recent
        // activity wins.
        bump_to_front(&state_for_task, &chat_id).await;
    });

    accepted_turn_response()
}

fn accepted_turn_response() -> Resp {
    Response::builder()
        .status(StatusCode::ACCEPTED)
        .header("Content-Type", "application/json")
        .body(boxed(Bytes::from_static(br#"{"ok":true}"#)))
        .unwrap()
}

fn spawn_direct_slash_turn(
    state: Arc<HttpState>,
    handle: Arc<ChatHandle>,
    chat_id: String,
    settings: Settings,
    prompt: String,
    attachments_present: bool,
) {
    let history = state.history.clone();
    let files = Arc::clone(&state.files);
    let file_id = Arc::clone(&state.file_id);
    let artefacts = Arc::clone(&state.artefacts);
    let artefact_id = Arc::clone(&state.artefact_id);
    let data_dir = state.data_dir.clone();
    let ingest = Arc::clone(&state.ingest);
    let export = Arc::clone(&state.export);

    tokio::spawn(async move {
        let mut output = SseOutput {
            chat_id: chat_id.clone(),
            tx: handle.events.clone(),
            replay: Arc::clone(&handle.replay),
            files,
            next_file_id: file_id,
            artefacts,
            next_artefact_id: artefact_id,
            data_dir,
            pending: Some(Arc::clone(&handle)),
            current_tool_use_id: None,
            ingest,
            export,
        };

        let initial_messages = history
            .as_ref()
            .and_then(|h| h.load(&chat_id).ok())
            .unwrap_or_default();

        match crate::controller::slash::dispatch_without_llm(
            &mut output,
            &settings,
            &prompt,
            attachments_present,
            initial_messages,
        )
        .await
        {
            Ok(Some(messages)) => {
                if let Some(h) = history.as_ref()
                    && let Err(e) = h.save(&chat_id, &messages)
                {
                    tracing::warn!(error = %e, chat_id = %chat_id, "failed to save direct slash turn");
                }
            }
            Ok(None) => {
                tracing::warn!(chat_id = %chat_id, prompt = %prompt, "direct slash fast path had nothing to handle");
                handle.emit(SseEvent::LlmError {
                    message: "slash command was not handled".to_string(),
                });
            }
            Err(e) => {
                tracing::warn!(error = %e, chat_id = %chat_id, "direct slash turn failed");
                handle.emit(SseEvent::LlmError {
                    message: e.sanitized_message(),
                });
            }
        }

        handle.emit(SseEvent::Done);
        handle.reset_replay();
        handle
            .busy
            .store(false, std::sync::atomic::Ordering::SeqCst);
        bump_to_front(&state, &chat_id).await;
    });
}

async fn checkpoint_accepted_turn(
    handle: &Arc<ChatHandle>,
    history: Option<&Arc<dyn dyson_persistence::ChatHistory>>,
    chat_id: &str,
    checkpoint: &Message,
) -> dyson_core::error::Result<bool> {
    let Some(history) = history else {
        return Ok(false);
    };

    let mut messages = {
        let guard = handle.agent.lock().await;
        match guard.as_ref() {
            Some(agent) => agent.messages().to_vec(),
            None => history.load(chat_id)?,
        }
    };
    messages.push(checkpoint.clone());
    history.save(chat_id, &messages)?;
    Ok(true)
}

fn accepted_turn_checkpoint_message(
    prompt: &str,
    attachments: &[crate::media::Attachment],
) -> Message {
    if attachments.is_empty() {
        return Message::user(prompt);
    }

    let mut blocks = Vec::new();
    if !prompt.is_empty() {
        blocks.push(ContentBlock::Text {
            text: prompt.to_string(),
        });
    }
    for attachment in attachments {
        let name = attachment
            .file_name
            .as_deref()
            .map(single_line_label)
            .unwrap_or_else(|| "attachment".to_string());
        blocks.push(ContentBlock::Text {
            text: format!(
                "[Attachment queued: {name} ({}, {} bytes)]",
                attachment.mime_type,
                attachment.data.len()
            ),
        });
    }
    Message::user_multimodal(blocks)
}

fn single_line_label(value: &str) -> String {
    value
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

fn drop_checkpoint_tail(agent: &mut crate::agent::Agent, checkpoint: &Message) -> bool {
    let (messages, dropped) =
        drop_checkpoint_tail_from_messages(agent.messages().to_vec(), checkpoint);
    if dropped {
        agent.set_messages(messages);
    }
    dropped
}

fn drop_checkpoint_tail_from_messages(
    mut messages: Vec<Message>,
    checkpoint: &Message,
) -> (Vec<Message>, bool) {
    if !messages.last().is_some_and(|m| same_message(m, checkpoint)) {
        return (messages, false);
    }
    messages.pop();
    (messages, true)
}

async fn maybe_execute_slash_turn(
    agent: &mut crate::agent::Agent,
    output: &mut dyn Output,
    settings: &Settings,
    prompt: &str,
    attachments: &[crate::media::Attachment],
) -> dyson_core::error::Result<Option<String>> {
    match crate::controller::slash::dispatch_executable(
        agent,
        output,
        settings,
        prompt,
        !attachments.is_empty(),
    )
    .await?
    {
        crate::controller::slash::SlashDispatch::Handled(text) => Ok(Some(text)),
        crate::controller::slash::SlashDispatch::NotSlash
        | crate::controller::slash::SlashDispatch::BuiltinOrUnhandled => Ok(None),
    }
}

fn same_message(a: &Message, b: &Message) -> bool {
    a.role == b.role && a.content == b.content
}

fn title_needs_generation(title: &str) -> bool {
    let t = title.trim();
    t.is_empty() || t.eq_ignore_ascii_case(PLACEHOLDER_TITLE)
}

fn spawn_title_generation(
    state: Arc<HttpState>,
    handle: Arc<ChatHandle>,
    chat_id: String,
    prompt: String,
    model: String,
    client: RateLimitedHandle<Box<dyn LlmClient>>,
) {
    tokio::spawn(async move {
        // Scoped like the turn itself, so the title call carries this chat's
        // `x-dyson-conversation-id` to Swarm as every other call of it does.
        let title = crate::telemetry::CONVERSATION_ID
            .scope(Some(chat_id.clone()), generate_title(client, model, prompt))
            .await;
        match title {
            Ok(title) => {
                handle.set_title(title.clone());
                if let Ok(mut titles) = state.titles.lock() {
                    titles.insert(chat_id.clone(), title.clone());
                }
                if let Some(h) = state.history.as_ref()
                    && let Err(e) = h.save_title(&chat_id, &title)
                {
                    tracing::warn!(error = %e, chat_id = %chat_id, "failed to save generated chat title");
                }
                handle.emit(SseEvent::Title { title });
            }
            Err(e) => {
                tracing::warn!(error = %e, chat_id = %chat_id, "background chat title generation failed");
            }
        }
    });
}

async fn generate_title(
    client: RateLimitedHandle<Box<dyn LlmClient>>,
    model: String,
    prompt: String,
) -> dyson_core::error::Result<String> {
    let config = CompletionConfig {
        model,
        // Reasoning models can spend hundreds of tokens on hidden
        // thinking before producing the short visible title.
        max_tokens: 1024,
        // Current Claude and GPT models refuse a request that sets a
        // temperature, so the title is asked for at the provider's default.
        temperature: None,
        api_tool_injections: Vec::new(),
    };
    let system = "You create concise chat titles. Return only a short title, 2-6 words, with no quotes, markdown, or trailing punctuation.";
    let user = format!(
        "Create a title for this new chat from the user's first message:\n\n{}",
        prompt.trim()
    );
    let messages = vec![Message::user(&user)];
    let response = client
        .access()?
        .stream(
            &messages,
            system,
            "",
            &[],
            &std::collections::HashMap::new(),
            &config,
        )
        .await?;
    let mut stream = response.stream;
    let mut raw = String::new();
    while let Some(event) = stream.next().await {
        match event? {
            StreamEvent::TextDelta(delta) => raw.push_str(&delta),
            StreamEvent::MessageComplete { .. } => break,
            StreamEvent::Error(e) => return Err(e),
            _ => {}
        }
    }
    clean_generated_title(&raw).ok_or_else(|| {
        dyson_core::error::DysonError::Llm("title generation returned empty title".into())
    })
}

fn clean_generated_title(raw: &str) -> Option<String> {
    let mut title = raw.lines().find(|line| !line.trim().is_empty())?.trim();
    if let Some(rest) = title.strip_prefix("Title:") {
        title = rest.trim();
    } else if let Some(rest) = title.strip_prefix("title:") {
        title = rest.trim();
    }
    let mut title = title
        .trim_matches(|c: char| c == '"' || c == '\'' || c == '`' || c == '*' || c == '#')
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    while matches!(
        title.chars().last(),
        Some('.' | '!' | '?' | ':' | ';' | ',')
    ) {
        title.pop();
    }
    if title.chars().count() > 64 {
        title = title.chars().take(64).collect::<String>();
        title = title.trim().to_string();
    }
    if title.is_empty() || title_needs_generation(&title) {
        None
    } else {
        Some(title)
    }
}

/// Combine N queued turns into a single prompt + attachment set so the
/// agent sees one coherent user message instead of having to deduce
/// they came from separate POSTs.  Single-turn drains pass through
/// unchanged; multi-turn drains get a numbered preamble so the agent
/// answers them as discrete asks.
pub(crate) fn coalesce_queued(
    turns: Vec<super::super::state::QueuedTurn>,
) -> (String, Vec<crate::media::Attachment>) {
    let mut all_attachments = Vec::new();
    for t in &turns {
        for a in &t.attachments {
            // Validated at enqueue, but defend against on-disk
            // corruption — a single bad attachment must not abort the
            // whole drain.
            match base64::engine::general_purpose::STANDARD.decode(a.data_base64.as_bytes()) {
                Ok(bytes) => all_attachments.push(crate::media::Attachment {
                    data: bytes,
                    mime_type: a.mime_type.clone(),
                    file_name: a.name.clone(),
                }),
                Err(e) => {
                    tracing::warn!(error = %e, name = ?a.name, "queued attachment had malformed base64; skipping")
                }
            }
        }
    }
    let prompt = if turns.len() == 1 {
        turns.into_iter().next().expect("len==1 checked").prompt
    } else {
        use std::fmt::Write as _;
        let mut s = format!(
            "I sent {} more messages while you were working:\n\n",
            turns.len()
        );
        for (i, t) in turns.iter().enumerate() {
            let _ = write!(s, "{}. {}\n\n", i + 1, t.prompt);
        }
        s.trim_end().to_string()
    };
    (prompt, all_attachments)
}

#[cfg(test)]
mod tests {
    use super::super::super::state::{QueuedAttachment, QueuedTurn};
    use super::*;
    use crate::agent::rate_limiter::RateLimitedHandle;
    use crate::auth::Credential;
    use crate::llm::{LlmClient, ToolDefinition};
    use crate::sandbox::Sandbox;
    use crate::sandbox::no_sandbox::DangerousNoSandbox;
    use crate::skill::Skill;

    struct PanicLlm;

    #[async_trait::async_trait]
    impl LlmClient for PanicLlm {
        async fn stream(
            &self,
            _messages: &[Message],
            _system: &str,
            _system_suffix: &str,
            _tools: &[ToolDefinition],
            _tool_instances: &std::collections::HashMap<
                String,
                std::sync::Arc<dyn crate::tool::Tool>,
            >,
            _config: &CompletionConfig,
        ) -> dyson_core::error::Result<crate::llm::StreamResponse> {
            panic!("slash skill dispatch must not call the LLM");
        }
    }

    #[test]
    fn coalesce_single_turn_passes_through() {
        let (prompt, atts) = coalesce_queued(vec![QueuedTurn {
            prompt: "hello".into(),
            attachments: vec![],
            provider: None,
            model: None,
            queue_mode: None,
        }]);
        assert_eq!(prompt, "hello");
        assert!(atts.is_empty());
    }

    #[tokio::test]
    async fn slash_dispatch_executes_skill_without_llm_call() {
        let tmp = tempfile::tempdir().unwrap();
        let skill_dir = tmp.path().join("skills/skill-echo");
        std::fs::create_dir_all(skill_dir.join("bin")).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "Echoes input\n\nInstructions.\n",
        )
        .unwrap();
        std::fs::write(skill_dir.join("bin/run.sh"), "cat\n").unwrap();
        std::fs::write(
            skill_dir.join("dyson-skill.json"),
            r#"{
              "schema_version": 2,
              "name": "skill-echo",
              "description": "Echoes input",
              "slash_command": "/skill-echo",
              "execution": { "kind": "script", "entrypoint": "bin/run.sh", "timeout_ms": 5000 }
            }"#,
        )
        .unwrap();

        let mut settings = Settings::default();
        settings.workspace.connection_string =
            Credential::new(tmp.path().to_string_lossy().to_string());
        let skills: Vec<Box<dyn Skill>> = vec![Box::new(
            crate::skill::local::LocalSkill::from_dir(&skill_dir).unwrap(),
        )];
        let sandbox: Arc<dyn Sandbox> = Arc::new(DangerousNoSandbox::new(
            crate::sandbox::SandboxBypassGuard::for_test(),
        ));
        let mut agent = crate::agent::Agent::new(
            RateLimitedHandle::unlimited(Box::new(PanicLlm)),
            sandbox,
            skills,
            &settings.agent,
            None,
            0,
            None,
            None,
        )
        .unwrap();
        let mut output = crate::controller::recording::RecordingOutput::new();

        let handled =
            maybe_execute_slash_turn(&mut agent, &mut output, &settings, "/skill-echo hello", &[])
                .await
                .unwrap();

        let text = handled.expect("slash command handled");
        assert!(text.contains("\"raw\":\"hello\""), "{text}");
        assert!(output.text().contains("\"raw\":\"hello\""));
        assert_eq!(agent.messages().len(), 2);
        assert!(matches!(
            agent.messages()[0].content.first(),
            Some(ContentBlock::Text { text }) if text == "/skill-echo hello"
        ));
    }

    #[tokio::test]
    async fn unknown_slash_command_is_not_sent_to_llm() {
        let tmp = tempfile::tempdir().unwrap();
        let mut settings = Settings::default();
        settings.workspace.connection_string =
            Credential::new(tmp.path().to_string_lossy().to_string());
        let sandbox: Arc<dyn Sandbox> = Arc::new(DangerousNoSandbox::new(
            crate::sandbox::SandboxBypassGuard::for_test(),
        ));
        let mut agent = crate::agent::Agent::new(
            RateLimitedHandle::unlimited(Box::new(PanicLlm)),
            sandbox,
            Vec::new(),
            &settings.agent,
            None,
            0,
            None,
            None,
        )
        .unwrap();
        let mut output = crate::controller::recording::RecordingOutput::new();

        let handled = maybe_execute_slash_turn(&mut agent, &mut output, &settings, "/wat", &[])
            .await
            .unwrap();

        let text = handled.expect("unknown slash command handled");
        assert!(text.contains("Unknown slash command '/wat'"));
        assert!(output.text().contains("Unknown slash command"));
        assert_eq!(agent.messages().len(), 2);
    }

    #[test]
    fn coalesce_multi_turn_numbers_with_preamble() {
        let (prompt, _) = coalesce_queued(vec![
            QueuedTurn {
                prompt: "first".into(),
                attachments: vec![],
                provider: None,
                model: None,
                queue_mode: None,
            },
            QueuedTurn {
                prompt: "second".into(),
                attachments: vec![],
                provider: None,
                model: None,
                queue_mode: None,
            },
            QueuedTurn {
                prompt: "third".into(),
                attachments: vec![],
                provider: None,
                model: None,
                queue_mode: None,
            },
        ]);
        assert!(prompt.starts_with("I sent 3 more messages while you were working:"));
        assert!(prompt.contains("1. first"));
        assert!(prompt.contains("2. second"));
        assert!(prompt.contains("3. third"));
    }

    #[test]
    fn coalesce_merges_attachments_in_order() {
        use base64::Engine;
        let b64 = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);
        let (_, atts) = coalesce_queued(vec![
            QueuedTurn {
                prompt: "a".into(),
                attachments: vec![QueuedAttachment {
                    mime_type: "image/png".into(),
                    name: Some("one.png".into()),
                    data_base64: b64(b"\x89PNG one"),
                }],
                provider: None,
                model: None,
                queue_mode: None,
            },
            QueuedTurn {
                prompt: "b".into(),
                attachments: vec![QueuedAttachment {
                    mime_type: "image/png".into(),
                    name: Some("two.png".into()),
                    data_base64: b64(b"\x89PNG two"),
                }],
                provider: None,
                model: None,
                queue_mode: None,
            },
        ]);
        assert_eq!(atts.len(), 2);
        assert_eq!(atts[0].file_name.as_deref(), Some("one.png"));
        assert_eq!(atts[1].file_name.as_deref(), Some("two.png"));
        assert_eq!(atts[0].data, b"\x89PNG one");
        assert_eq!(atts[1].data, b"\x89PNG two");
    }

    #[test]
    fn coalesce_skips_malformed_base64_attachment() {
        let (_, atts) = coalesce_queued(vec![QueuedTurn {
            prompt: "x".into(),
            attachments: vec![QueuedAttachment {
                mime_type: "image/png".into(),
                name: Some("bad.png".into()),
                data_base64: "not!!!base64".into(),
            }],
            provider: None,
            model: None,
            queue_mode: None,
        }]);
        assert!(
            atts.is_empty(),
            "malformed attachment must be skipped, not panic"
        );
    }

    #[test]
    fn clean_generated_title_strips_model_wrapping() {
        assert_eq!(
            clean_generated_title("Title: \"Investigate Login Failure.\"\n").as_deref(),
            Some("Investigate Login Failure")
        );
        assert_eq!(clean_generated_title("New conversation"), None);
    }

    #[test]
    fn accepted_turn_checkpoint_records_attachment_placeholders() {
        let msg = accepted_turn_checkpoint_message(
            "inspect this",
            &[crate::media::Attachment {
                data: b"hello".to_vec(),
                mime_type: "text/plain".into(),
                file_name: Some("notes\n.txt".into()),
            }],
        );
        assert_eq!(msg.role, dyson_core::message::Role::User);
        assert_eq!(
            msg.content,
            vec![
                ContentBlock::Text {
                    text: "inspect this".into()
                },
                ContentBlock::Text {
                    text: "[Attachment queued: notes .txt (text/plain, 5 bytes)]".into()
                },
            ]
        );
    }

    #[test]
    fn checkpoint_tail_drop_removes_only_the_provisional_tail() {
        let checkpoint = Message::user("still running");
        let (messages, dropped) = drop_checkpoint_tail_from_messages(
            vec![Message::user("before"), checkpoint.clone()],
            &checkpoint,
        );
        assert!(dropped);
        assert_eq!(messages.len(), 1);
        assert!(same_message(&messages[0], &Message::user("before")));

        let (messages, dropped) =
            drop_checkpoint_tail_from_messages(vec![Message::user("before")], &checkpoint);
        assert!(!dropped);
        assert_eq!(messages.len(), 1);
        assert!(same_message(&messages[0], &Message::user("before")));
    }

    /// Regression for the chat-stuck-on-warmup-placeholder bug.
    ///
    /// The per-chat HotReloader watches dyson.json so swarm's runtime
    /// `/api/admin/configure` patches (proxy_token / proxy_base /
    /// models) trigger a per-chat agent rebuild on the next turn.
    /// Before the fix this reloader was constructed with `None` for
    /// the config path, so the cached agent kept its first-turn
    /// `warmup-placeholder` client for the lifetime of the chat —
    /// every turn 401'd against `https://api.openai.com` with the
    /// placeholder bearer.
    ///
    /// This test stands in for the live setup: a reloader anchored on
    /// a dyson.json file must report the file-changed signal that
    /// drives the rebuild branch in the spawned task above.
    #[tokio::test]
    async fn config_changes_are_picked_up_by_per_chat_reloader() {
        use std::time::Duration;
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg = dir.path().join("dyson.json");
        std::fs::write(&cfg, r#"{"agent":{}}"#).expect("seed config");

        let mut reloader = crate::config::hot_reload::HotReloader::new(Some(&cfg), None);

        let (changed, _) = reloader.check().await.expect("check");
        assert!(!changed, "fresh reloader must not falsely report change");

        tokio::time::sleep(Duration::from_millis(50)).await;
        std::fs::write(
            &cfg,
            r#"{"agent":{},"providers":{"openrouter":{"type":"openai","api_key":"dy-real","base_url":"https://swarm.example/llm/openrouter"}}}"#,
        )
        .expect("rewrite config");

        let (changed, _) = reloader.check().await.expect("check after change");
        assert!(
            changed,
            "the per-chat reloader must observe dyson.json changes — \
             without this the cached agent keeps its warmup-placeholder client \
             for the lifetime of the chat"
        );
    }
}

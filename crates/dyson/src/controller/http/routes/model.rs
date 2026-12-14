// ===========================================================================
// /api/model — switch the LLM provider/model for one or all loaded chats.
//
// Persists to `dyson.json` AND sets a runtime override so the next
// agent built from settings (new chat, first-use hydration) inherits
// the choice.
// ===========================================================================

use std::sync::Arc;

use hyper::Request;

use super::super::responses::{
    Resp, bad_request, json_error, json_ok, not_found, read_json_capped, service_unavailable,
};
use super::super::state::{ChatHandle, HttpState, RuntimeModelSelection};
use super::super::wire::{MAX_SMALL_BODY, ModelSwitchBody};

fn resolve_model_switch(
    state: &HttpState,
    body: &ModelSwitchBody,
) -> Result<(RuntimeModelSelection, String, crate::config::LlmProvider), Box<Resp>> {
    if state.cyber_enabled() && body.provider != "openrouter" {
        return Err(Box::new(json_error(
            hyper::StatusCode::FORBIDDEN,
            "switching to a non-Swarm provider is disabled in cyber mode",
        )));
    }
    let snapshot = state.settings_snapshot();
    let provider_cfg = snapshot.providers.get(&body.provider).ok_or_else(|| {
        Box::new(bad_request(&format!(
            "unknown provider '{}'",
            body.provider
        )))
    })?;
    let model = body
        .model
        .clone()
        .or_else(|| provider_cfg.models.first().cloned())
        .unwrap_or_default();
    if model.is_empty() {
        return Err(Box::new(bad_request("provider has no configured models")));
    }
    let provider_type = provider_cfg.provider_type.clone();
    let selection = RuntimeModelSelection::new(body.provider.clone(), model.clone())
        .map_err(|e| Box::new(bad_request(&e)))?;
    // The caller swaps, persists and reports the model exactly as requested;
    // only the selection carries the trimmed form.
    Ok((selection, model, provider_type))
}

async fn swap_loaded_agents(
    state: &HttpState,
    chat_id: Option<&str>,
    client_for_swap: crate::agent::rate_limiter::RateLimitedHandle<Box<dyn crate::llm::LlmClient>>,
    model: &str,
    provider_type: &crate::config::LlmProvider,
) -> Result<usize, Box<Resp>> {
    let chats = state.chats.lock().await;
    let targets: Vec<Arc<ChatHandle>> = match chat_id {
        Some(id) => match chats.get(id) {
            Some(h) => vec![Arc::clone(h)],
            None => return Err(Box::new(not_found())),
        },
        None => chats.values().cloned().collect(),
    };
    drop(chats);

    let mut swapped = 0usize;
    for handle in targets {
        let mut guard = handle.agent.lock().await;
        if let Some(agent) = guard.as_mut() {
            agent.swap_client(client_for_swap.clone(), model, provider_type);
            swapped += 1;
        }
    }
    Ok(swapped)
}

pub(super) async fn post(req: Request<hyper::body::Incoming>, state: Arc<HttpState>) -> Resp {
    let body: ModelSwitchBody = match read_json_capped(req, MAX_SMALL_BODY).await {
        Ok(b) => b,
        Err(e) => return bad_request(&e),
    };
    let (selection, model, provider_type) = match resolve_model_switch(&state, &body) {
        Ok(resolved) => resolved,
        Err(resp) => return *resp,
    };
    let client_for_swap = match state.registry.get(selection.provider()) {
        Ok(client) => client,
        Err(e) => {
            tracing::warn!(error = %e, provider = selection.provider(), "model switch provider is not ready");
            return service_unavailable(&format!(
                "provider '{}' is not ready: {}",
                selection.provider(),
                e.sanitized_message()
            ));
        }
    };

    // Swarm is the durable authority for managed instances. Persist before
    // mutating loaded chats so a failed control-plane write cannot leave the
    // UI claiming a switch that the next restart will discard.
    if let Err(error) =
        crate::swarm_state_sync::persist_model_selection(selection.provider(), selection.model())
            .await
    {
        tracing::warn!(
            error = %error,
            provider = selection.provider(),
            model = selection.model(),
            "model switch was not persisted by swarm"
        );
        return service_unavailable(
            "Swarm could not save the model selection; the active model was not changed",
        );
    }

    let swapped = match swap_loaded_agents(
        &state,
        body.chat_id.as_deref(),
        client_for_swap,
        &model,
        &provider_type,
    )
    .await
    {
        Ok(n) => n,
        Err(resp) => return *resp,
    };

    // Persist to dyson.json so the choice survives a restart and a
    // new conversation picks it up as the default.  Before this
    // fix the web UI silently lost its model switch the next time
    // any code rebuilt an agent from `Settings` — Telegram's
    // `/model` command already writes through the same helper, so
    // without this HTTP the two controllers fought each other.
    if let Some(cp) = state.config_path.as_ref() {
        crate::config::loader::persist_model_selection(cp, &body.provider, &model);
    }
    // In-memory override so the *next* agent this process builds
    // (new chat, first-use hydration, etc.) also picks up the
    // choice without needing a restart.  `state.settings` is
    // frozen from startup; without this, post_model would only
    // affect already-running agents.
    //
    // Recover from poisoning — silently skipping the assignment
    // would mean the operator's model choice is dropped on the
    // floor for the rest of the process if any prior caller
    // panicked.
    let mut slot = match state.runtime_model.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    *slot = Some(selection);
    drop(slot);

    json_ok(&serde_json::json!({
        "ok": true,
        "provider": body.provider,
        "model": model,
        "swapped": swapped,
    }))
}

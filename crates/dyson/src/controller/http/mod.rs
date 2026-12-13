// ===========================================================================
// HTTP controller — web UI + JSON API + SSE event stream.
//
// Hosts the React UI at `/` (always served from the embedded build —
// `build.rs` picks up frontend changes via mtime-gated `npm run build`)
// and exposes a small JSON API plus per-conversation Server-Sent Events:
//
//   GET  /                          → index.html (Vite-built bundle)
//   GET  /assets/*                  → hashed JS/CSS/font chunks
//   GET  /api/conversations         → list this controller's chats
//   POST /api/conversations         → create new chat → { id, title }
//   GET  /api/conversations/:id     → load Vec<MessageDto>
//   POST /api/conversations/:id/turn{prompt} → 202; events stream via SSE
//   POST /api/conversations/:id/cancel       → cooperative cancellation
//   GET  /api/conversations/:id/events       → SSE stream of agent events
//   GET  /api/providers             → providers from settings
//   GET  /api/skills                → tool inventory (from a representative agent)
//
// Conversations are persisted through ChatHistory and hydrated into in-memory
// chat handles on demand. Bind to 127.0.0.1 by default.
//
// Inbound auth: on a loopback bind the `auth` field is optional and
// defaults to `DangerousNoAuth` (the loopback threat model is a single
// trusted operator).  On any other bind the field is required;
// omitting it refuses to start.  `DangerousNoAuth` is the opt-in
// escape hatch, modeled on `--dangerous-no-sandbox`; `Bearer` is
// enforced on every `/api/*` request via the shared `Auth` trait.
// ===========================================================================

use std::convert::Infallible;
use std::sync::Arc;

use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use tokio::net::TcpListener;

use crate::auth::{Auth, DangerousNoAuth, HashedBearerAuth, OidcAuth};
use crate::chat_history::create_chat_history;
use crate::config::{ControllerConfig, Settings};
use crate::feedback::FeedbackStore;
use crate::util::resolve_tilde;
use dyson_core::error::DysonError;
use dyson_persistence::ChatHistory;

use super::{AgentMode, ClientRegistry, Controller, Output, build_agent_with_cyber};

mod artefact_access;
mod artifact_export;
mod assets;
mod config;
mod output;
mod responses;
mod routes;
mod state;
mod stores;
mod subagent_events;
mod wire;

use config::{HttpAuthConfig, HttpControllerConfigRaw, HttpTlsConfig, is_loopback_bind};
pub use routes::admin::preseed_configure_hash;
pub use state::HttpState;
pub use subagent_events::SubagentEventBus;
// Re-exported so subagent tee tests in `crate::skill::subagent::tests`
// can assert on the wire frames without reaching into the private
// `wire` module.  `SseEvent` is documented as the SSE wire format and
// already serialises into the public `/events` stream — promoting it
// here doesn't expand the surface beyond what's already on the wire.
use state::ChatHandle;
use wire::AuthMode;

/// How long a chat's cached agent may sit idle (no turn activity) before
/// the eviction sweep drops it.  Rebuilding from the on-disk transcript is
/// cheap next to holding every opened chat's full history in memory.
const AGENT_IDLE_EVICTION: std::time::Duration = std::time::Duration::from_secs(30 * 60);

/// Cadence of the idle-agent eviction sweep.
const AGENT_EVICT_SWEEP_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5 * 60);
pub use wire::SseEvent;

// ---------------------------------------------------------------------------
// HttpController
// ---------------------------------------------------------------------------

pub struct HttpController {
    bind: String,
    init: AuthInit,
    tls: Option<HttpTlsConfig>,
    /// Witness that this controller is permitted to serve plain HTTP on
    /// a non-loopback bind.  `Some(_)` iff the operator set
    /// `dangerous_no_tls: true` in `dyson.json` and the controller is
    /// NOT also configured with an ACME `tls` block — i.e. we are
    /// genuinely running plain HTTP and the operator explicitly opted
    /// into it.  Loopback binds with no `tls` field do NOT mint this
    /// guard; their lack of TLS is implicit and the OS isolates the
    /// port, so there's nothing to attest.
    ///
    /// The guard exists so any future code path that wants to behave
    /// differently in the plain-HTTP-on-public-bind case (cookie
    /// flags, security-header relaxations, runtime warnings, audit
    /// emissions) is forced to receive the unforgeable capability
    /// rather than read a bare `bool` that anyone could flip.
    tls_bypass: Option<TlsBypassGuard>,
}

/// Unforgeable capability that authorises serving plain HTTP on a
/// non-loopback bind.  Without this guard, the only way for a
/// controller to omit TLS is to bind loopback — where the OS already
/// isolates the port to the local user.
///
/// Construction is gated to a single named constructor that matches
/// the operator-facing config knob, so audits trace every public-bind
/// plaintext path back to one site (the config gate in
/// `HttpController::from_config`).
///
/// Private field, named constructor — same shape as
/// `RawKmsAccessGuard` / `AuthBypassGuard`.
#[must_use = "TlsBypassGuard does nothing on its own; store it in HttpController so the controller's plaintext posture is auditable"]
#[derive(Clone, Debug)]
pub struct TlsBypassGuard {
    _seal: (),
}

impl TlsBypassGuard {
    /// Mint the guard for the operator config knob
    /// `dangerous_no_tls: true`.  Emits a debug trace so the audit
    /// surface lines up with `AuthBypassGuard`.
    fn for_operator_dangerous_no_tls_config() -> Self {
        tracing::debug!(
            target: "http.bypass",
            purpose = "operator_dangerous_no_tls_config",
            "TlsBypassGuard minted: http controller will serve plain HTTP on a non-loopback bind"
        );
        Self { _seal: () }
    }
}

/// What `from_config` parsed out of the operator's `auth` block.
/// `Ready` covers everything we can build synchronously: it holds both
/// the live `Auth` impl and the public-discovery shape the SPA needs.
/// `PendingOidc` parks an OIDC config until `run()` can `.await` the
/// `.well-known` fetch — discovery there fails the controller fast
/// rather than silently returning 401s.
enum AuthInit {
    Ready {
        auth: Arc<dyn Auth>,
        mode: AuthMode,
    },
    PendingOidc {
        issuer: String,
        audience: String,
        required_scopes: Vec<String>,
        allowed_sub: Option<String>,
    },
}

impl HttpController {
    pub fn from_config(config: &ControllerConfig) -> Option<Self> {
        if config.controller_type != "http" {
            return None;
        }
        let raw: HttpControllerConfigRaw = match serde_json::from_value(config.config.clone()) {
            Ok(c) => c,
            Err(e) => {
                tracing::error!(
                    error = %e,
                    "failed to parse http controller config — is `auth` set? \
                     (use {{\"type\":\"dangerous_no_auth\"}} to run unauthenticated)"
                );
                return None;
            }
        };
        let auth_config = match raw.auth {
            Some(a) => a,
            None => {
                // Loopback gets the break: a single trusted operator is
                // the loopback threat model, so unset `auth` defaults to
                // DangerousNoAuth.  Any other bind must name a mechanism
                // — otherwise we'd be silently exposing an
                // unauthenticated endpoint.
                if is_loopback_bind(&raw.bind) {
                    HttpAuthConfig::DangerousNoAuth
                } else {
                    tracing::error!(
                        bind = %raw.bind,
                        "http controller: non-loopback bind requires an explicit `auth` field \
                         (use {{\"type\":\"dangerous_no_auth\"}} to run unauthenticated, or \
                         {{\"type\":\"bearer\",\"hash\":\"$argon2id$...\"}} to require a token)"
                    );
                    return None;
                }
            }
        };

        // TLS / dangerous-no-tls gate.  A non-loopback bind without
        // either an ACME `tls` block or an explicit `dangerous_no_tls`
        // flag refuses to start: plain HTTP on a public address would
        // expose bearer / OIDC tokens in flight, and we treat that as
        // a config bug, not a runtime warning.  Loopback binds skip
        // the gate — the OS already isolates the port.
        if !is_loopback_bind(&raw.bind) && raw.tls.is_none() && !raw.dangerous_no_tls {
            tracing::error!(
                bind = %raw.bind,
                "http controller: non-loopback bind requires either a `tls` block (Let's \
                 Encrypt domain + contact_email) or `dangerous_no_tls: true`.  Plain HTTP on \
                 a public address exposes auth tokens in flight."
            );
            return None;
        }
        if raw.tls.is_some() && raw.dangerous_no_tls {
            tracing::error!(
                "http controller: `tls` and `dangerous_no_tls` are mutually exclusive — pick one"
            );
            return None;
        }
        // Mint the unforgeable bypass guard iff the operator asked
        // for plain HTTP on a non-loopback bind.  Loopback + no-tls
        // does NOT mint the guard: that path is implicit and the OS
        // isolates the port, so there's nothing to attest.
        let tls_bypass = if raw.dangerous_no_tls && !is_loopback_bind(&raw.bind) {
            Some(TlsBypassGuard::for_operator_dangerous_no_tls_config())
        } else {
            None
        };
        let managed = matches!(&auth_config, HttpAuthConfig::Swarm { .. });
        let init = match auth_config {
            HttpAuthConfig::DangerousNoAuth => AuthInit::Ready {
                auth: Arc::new(DangerousNoAuth),
                mode: AuthMode::None,
            },
            HttpAuthConfig::Bearer { hash } | HttpAuthConfig::Swarm { hash } => {
                if hash.is_empty() {
                    tracing::error!("http controller: bearer auth configured with empty hash");
                    return None;
                }
                match HashedBearerAuth::from_phc(hash) {
                    Ok(a) => AuthInit::Ready {
                        auth: Arc::new(a),
                        mode: if managed {
                            AuthMode::SwarmBearer
                        } else {
                            AuthMode::Bearer
                        },
                    },
                    Err(e) => {
                        tracing::error!(
                            error = %e,
                            "http controller: bearer hash is not a valid argon2 PHC string \
                             (generate one with `dyson hash-bearer <plaintext>`)"
                        );
                        return None;
                    }
                }
            }
            HttpAuthConfig::Oidc {
                issuer,
                audience,
                required_scopes,
                allowed_sub,
            } => {
                if issuer.is_empty() || audience.is_empty() {
                    tracing::error!(
                        "http controller: oidc auth requires non-empty issuer and audience"
                    );
                    return None;
                }
                AuthInit::PendingOidc {
                    issuer,
                    audience,
                    required_scopes,
                    allowed_sub,
                }
            }
        };
        Some(Self {
            bind: raw.bind,
            init,
            tls: raw.tls,
            tls_bypass,
        })
    }
}

#[async_trait::async_trait]
impl Controller for HttpController {
    fn name(&self) -> &str {
        "http"
    }

    async fn run(
        &self,
        settings: &Settings,
        registry: &Arc<ClientRegistry>,
    ) -> dyson_core::error::Result<()> {
        // Build the live auth + its public-discovery shape.  For OIDC
        // we run `.well-known/openid-configuration` here, in async
        // land, so a misconfigured issuer fails the controller start
        // rather than leaving the endpoint silently rejecting every
        // request — same posture as the bearer hash check at
        // config-parse time.
        let (auth, auth_mode): (Arc<dyn Auth>, AuthMode) = match &self.init {
            AuthInit::Ready { auth, mode } => (Arc::clone(auth), mode.clone()),
            AuthInit::PendingOidc {
                issuer,
                audience,
                required_scopes,
                allowed_sub,
            } => {
                let built = OidcAuth::discover(
                    issuer,
                    audience.clone(),
                    required_scopes.clone(),
                    None,
                    allowed_sub.clone(),
                )
                .await?;
                let mode = AuthMode::Oidc {
                    issuer: built.issuer().to_string(),
                    authorization_endpoint: built.authorization_endpoint().to_string(),
                    token_endpoint: built.token_endpoint().map(str::to_string),
                    client_id: audience.clone(),
                    required_scopes: required_scopes.clone(),
                };
                tracing::info!(
                    issuer = %built.issuer(),
                    "http controller: oidc auth discovered"
                );
                (Arc::new(built) as Arc<dyn Auth>, mode)
            }
        };

        // Build the persistent ChatHistory; tolerate failure (controller
        // still works in memory-only mode).
        let history: Option<Arc<dyn ChatHistory>> =
            match create_chat_history(&settings.chat_history) {
                Ok(h) => Some(Arc::from(h)),
                Err(e) => {
                    tracing::warn!(error = %e, "http controller: chat history disabled");
                    None
                }
            };

        // Feedback store sits in the same directory as ChatHistory so
        // ratings made here land in the same files Telegram writes to.
        let feedback: Option<Arc<FeedbackStore>> = if history.is_some() {
            let dir = resolve_tilde(settings.chat_history.connection_string.expose());
            Some(Arc::new(FeedbackStore::new(dir)))
        } else {
            None
        };

        // Resolve the dyson.json path the operator started with so
        // `post_model` can persist the web UI's choice the same way
        // Telegram's /model command does, and `routes::admin::post`
        // can patch `providers.<agent.provider>.models` on swarm's
        // `/api/admin/configure` calls.  Goes through the shared
        // `resolve_config_path_for_runtime` so the path matches
        // whatever `command::listen` installed at startup — argv
        // alone misses the `dyson swarm` path (no `--config` flag,
        // systemd cwd is `/`), which is exactly how the
        // warmup-placeholder bug shipped twice before this consolidation.
        let config_path = super::resolve_config_path_for_runtime(None);

        // DNS-rebinding gate: only matters when the bind is loopback
        // AND auth is `DangerousNoAuth`.  Any other shape (bearer /
        // OIDC, or any non-loopback bind) trusts the operator's
        // routing — turning the gate on there would 421 every reverse-
        // proxy deployment whose public Host doesn't match `127.0.0.1`.
        let loopback_only_host_check =
            is_loopback_bind(&self.bind) && matches!(auth_mode, AuthMode::None);
        // Surface the OIDC `allowed_sub` (when set) on state so the
        // SSE ticket consumer enforces the same single-user lock the
        // header-bearer path enforces in `OidcAuth::validate_request`.
        let allowed_identity = match &self.init {
            AuthInit::PendingOidc { allowed_sub, .. } => allowed_sub.clone(),
            AuthInit::Ready { .. } => None,
        };
        let tls_enabled = self.tls.is_some();
        // The web UI can answer MCP `elicitation/create` prompts, so let
        // connected MCP servers advertise + use the elicitation capability.
        crate::skill::mcp::elicitation::enable_ui();
        let cyber = if settings.cyber.enabled {
            Some(
                crate::cyber::CyberRuntime::start(
                    settings,
                    Some(crate::swarm_state_sync::cyber_mirror_source()),
                    None,
                )
                .await?,
            )
        } else {
            None
        };
        let mut http_state = HttpState::new(
            settings.clone(),
            Arc::clone(registry),
            history.clone(),
            feedback.clone(),
            Arc::clone(&auth),
            auth_mode,
            config_path,
            loopback_only_host_check,
            allowed_identity,
            tls_enabled,
        );
        if let Some(cyber) = cyber {
            http_state = http_state.with_cyber(cyber);
        }
        let state = Arc::new(http_state);

        // Expose the artefact store across controllers so a file sent
        // through Telegram's `send_file` lands in the web UI's
        // Artefacts tab for the same chat id.  First installer wins —
        // running multiple HTTP controllers in one process is
        // unsupported.
        super::install_browser_artefact_sink(
            Arc::clone(&state) as Arc<dyn super::BrowserArtefactSink>
        );

        // Hydrate the chat list from disk so existing conversations show
        // up immediately in the left rail.
        if let Some(h) = history.as_ref() {
            match h.list() {
                Ok(ids) => {
                    let mut chats = state.chats.lock().await;
                    let mut order = state.order.lock().await;
                    for id in ids {
                        // Title heuristic: use the first user-text turn,
                        // or fall back to the chat id.  Cheap because we
                        // only load at startup.
                        let title = match h.load(&id) {
                            Ok(msgs) => routes::conversations::first_user_text(&msgs)
                                .unwrap_or_else(|| id.clone()),
                            Err(_) => id.clone(),
                        };
                        let handle = Arc::new(ChatHandle::new(
                            id.clone(),
                            title,
                            state.data_dir.as_deref(),
                        ));
                        // Pull persisted queued POSTs (if any) so a
                        // restart doesn't drop messages the user typed
                        // while the previous process was busy.
                        handle.hydrate_queue_from_disk().await;
                        chats.insert(id.clone(), handle);
                        order.push(id);
                    }
                    tracing::info!(
                        count = order.len(),
                        "http controller: hydrated chats from disk"
                    );
                }
                Err(e) => tracing::warn!(error = %e, "chat history list failed"),
            }
        }

        let listener = TcpListener::bind(&self.bind).await.map_err(|e| {
            DysonError::Config(format!(
                "failed to bind {} for http controller: {e}",
                self.bind
            ))
        })?;

        tracing::info!(
            bind = %self.bind,
            "HTTP controller listening — open http://{} in a browser",
            self.bind,
        );
        // The bypass guard carries the audit posture.  We don't read
        // its inner state — its mere presence on the controller means
        // the operator-facing config asked for plain HTTP on a public
        // bind, and that is what we shout about.
        if let Some(_bypass) = &self.tls_bypass {
            tracing::warn!(
                bind = %self.bind,
                "http controller: serving PLAIN HTTP on a non-loopback bind — `dangerous_no_tls` \
                 is set.  Bearer / OIDC tokens travel in cleartext; only safe behind a trusted \
                 network boundary (VPN, private LAN)."
            );
        }

        // Probe the configured auth to log which mechanism is active.
        // DangerousNoAuth is the only variant that validates an empty
        // HeaderMap successfully; treat that success as the loud warning
        // signal.  Everything else falls through to the info branch.
        let empty_headers = hyper::HeaderMap::new();
        match auth.validate_request(&empty_headers).await {
            Ok(info) if info.identity == "anonymous" => {
                tracing::warn!(
                    bind = %self.bind,
                    "HTTP controller running with DangerousNoAuth — every \
                     request is accepted. Only safe on loopback."
                );
            }
            _ => {
                tracing::info!(bind = %self.bind, "HTTP controller inbound auth enforced");
            }
        }

        // Subscribe to the program-level hot-reload broadcast (owned
        // by `command::listen`).  A single watcher polls dyson.json,
        // reloads the shared ClientRegistry, and publishes a fresh
        // `Arc<Settings>` here so every controller sees the change
        // without each running its own file watcher.  If nothing is
        // broadcasting (tests, controllers-that-don't-plumb-it-in),
        // the task becomes a no-op.
        if let Some(mut rx) = super::subscribe_settings_updates() {
            let state_for_task = Arc::clone(&state);
            tokio::spawn(async move {
                while rx.changed().await.is_ok() {
                    let fresh = rx.borrow().clone();
                    if let Ok(mut guard) = state_for_task.settings.write() {
                        *guard = (*fresh).clone();
                    }
                    tracing::info!("http controller: settings hot-reloaded");
                }
            });
        }

        // Idle-agent eviction sweep.  Every opened chat lazily builds and
        // then caches a full Agent — whole in-memory history including
        // restored base64 images — which previously lived until chat
        // deletion or process restart.  Reap agents idle past the
        // threshold; the next turn rebuilds transparently from the
        // on-disk transcript.
        {
            let state_for_evict = Arc::clone(&state);
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(AGENT_EVICT_SWEEP_INTERVAL);
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                loop {
                    tick.tick().await;
                    let evicted = state_for_evict.evict_idle_agents(AGENT_IDLE_EVICTION).await;
                    if evicted > 0 {
                        tracing::info!(evicted, "idle per-chat agents evicted");
                    }
                }
            });
        }

        // ACME / TLS startup.  When configured, build the rustls-acme
        // state, hand the resolver into a rustls ServerConfig, and
        // serve through a TlsAcceptor.  ACME state lives at
        // `~/.dyson/acme/<domain>/` so accounts and certs survive
        // restarts.  The flow is HTTP-01 over the same listener — a
        // background task drives the renewal loop.
        let tls_acceptor: Option<tokio_rustls::TlsAcceptor> = match &self.tls {
            Some(cfg) => Some(build_acme_acceptor(cfg).await?),
            None => None,
        };

        serve_loop(state, listener, tls_acceptor).await
    }
}

/// Build the ACME-driven rustls TLS acceptor.  Persists account +
/// certificate to `~/.dyson/acme/<domain>/`; spawns the renewal /
/// fetch task so the cert rotates well before expiry.  Returns an
/// acceptor the accept loop wraps every TCP stream in.
async fn build_acme_acceptor(
    cfg: &HttpTlsConfig,
) -> dyson_core::error::Result<tokio_rustls::TlsAcceptor> {
    use rustls_acme::AcmeConfig;
    use rustls_acme::caches::DirCache;
    use std::sync::Arc;

    // Cert + account state live next to the rest of dyson's state so
    // a `~/.dyson` snapshot captures everything needed to restart.
    let cache_dir = crate::util::resolve_tilde("~/.dyson/acme");
    if let Err(e) = std::fs::create_dir_all(&cache_dir) {
        return Err(dyson_core::error::DysonError::Config(format!(
            "cannot create acme cache dir {}: {e}",
            cache_dir.display()
        )));
    }

    let mut acme_cfg = AcmeConfig::new(vec![cfg.domain.clone()])
        .contact_push(format!("mailto:{}", cfg.contact_email))
        .cache(DirCache::new(cache_dir.clone()));
    acme_cfg = if cfg.staging {
        acme_cfg.directory_lets_encrypt(false)
    } else {
        acme_cfg.directory_lets_encrypt(true)
    };

    let mut state = acme_cfg.state();
    let resolver = state.resolver();
    let server_config = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_cert_resolver(resolver);
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server_config));

    // rustls-acme ships a Stream<Item = Result<...>> the operator
    // must drive forward to make progress.  Spawn a task to do
    // exactly that — every event is logged so operators can see
    // issuance / renewal in journalctl.
    let domain = cfg.domain.clone();
    tokio::spawn(async move {
        use futures_util::StreamExt;
        loop {
            match state.next().await {
                Some(Ok(ok)) => tracing::info!(domain = %domain, event = ?ok, "acme event"),
                Some(Err(e)) => tracing::warn!(domain = %domain, error = ?e, "acme error"),
                None => break,
            }
        }
    });

    tracing::info!(
        domain = %cfg.domain,
        cache = %cache_dir.display(),
        staging = cfg.staging,
        "TLS enabled — Let's Encrypt issuance via rustls-acme"
    );
    Ok(acceptor)
}

/// Accept loop, factored out of `Controller::run` so integration tests
/// can drive their own pre-bound listener (and discover the OS-assigned
/// port via `local_addr`).  Never returns under normal operation;
/// returns `Ok(())` only if the accept loop is cancelled by dropping
/// the task.
async fn serve_loop(
    state: Arc<HttpState>,
    listener: TcpListener,
    tls_acceptor: Option<tokio_rustls::TlsAcceptor>,
) -> dyson_core::error::Result<()> {
    serve_loop_with_peer_override(state, listener, tls_acceptor, None).await
}

async fn serve_loop_with_peer_override(
    state: Arc<HttpState>,
    listener: TcpListener,
    tls_acceptor: Option<tokio_rustls::TlsAcceptor>,
    peer_override: Option<std::net::SocketAddr>,
) -> dyson_core::error::Result<()> {
    // Cap simultaneous in-flight connections so a misbehaving client
    // (or a runaway test) can't exhaust file descriptors / RAM.  1024
    // is generous for a single-operator deployment but small enough
    // that a panic-restart can recover quickly.  An owned permit rides
    // into each spawned task and drops on connection close, freeing
    // the slot — no manual release path to forget.
    let conn_limit = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_CONNS));
    loop {
        // Acquire BEFORE accept so the OS keeps the SYN queue at the
        // kernel layer rather than letting userspace queue grow.
        let permit = match Arc::clone(&conn_limit).acquire_owned().await {
            Ok(p) => p,
            Err(_) => return Ok(()), // Semaphore closed → controller shutting down.
        };
        let (stream, accepted_addr) = match listener.accept().await {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(error = %e, "http accept error");
                drop(permit);
                continue;
            }
        };
        let peer_addr = peer_override.unwrap_or(accepted_addr);
        // Cyber peer guard: drop TCP connections originating on a container
        // bridge interface (docker0 / br-* / cni* / veth*) immediately before
        // parsing any HTTP bytes.
        if let Some(ref cyber) = state.cyber
            && let Some(iface) = dyson_cyber::peers::container_peer(
                cyber.peer_classifier.routes_path(),
                peer_addr.ip(),
            )
        {
            tracing::warn!(peer = %peer_addr, iface, "cyber peer guard: dropped container-bridge connection");
            drop(stream);
            drop(permit);
            continue;
        }
        let state = Arc::clone(&state);
        let tls_acceptor = tls_acceptor.clone();
        tokio::spawn(async move {
            let _permit = permit; // Held until connection close.
            // Branch on whether TLS is configured.  Both paths go
            // through the same `service_fn` dispatcher; the only
            // difference is the IO type fed to hyper.
            let svc_state = Arc::clone(&state);
            let svc = service_fn(move |req| {
                let state = Arc::clone(&svc_state);
                async move {
                    Ok::<_, Infallible>(
                        routes::dispatch_with_peer(req, state, Some(peer_addr)).await,
                    )
                }
            });
            match tls_acceptor {
                Some(acceptor) => {
                    let tls_stream = match acceptor.accept(stream).await {
                        Ok(s) => s,
                        Err(e) => {
                            tracing::debug!(error = %e, "TLS handshake failed");
                            return;
                        }
                    };
                    let io = TokioIo::new(tls_stream);
                    if let Err(e) = http1::Builder::new()
                        .serve_connection(io, svc)
                        .with_upgrades()
                        .await
                    {
                        tracing::debug!(error = %e, "http connection ended");
                    }
                }
                None => {
                    let io = TokioIo::new(stream);
                    if let Err(e) = http1::Builder::new()
                        .serve_connection(io, svc)
                        .with_upgrades()
                        .await
                    {
                        tracing::debug!(error = %e, "http connection ended");
                    }
                }
            }
        });
    }
}

/// Per-controller concurrent-connection ceiling.  Internal limit only —
/// no external visibility / config surface.
const MAX_CONCURRENT_CONNS: usize = 1024;

// Test-only helpers that integration tests call into.  Always compiled
// (cfg(test) is per-crate; integration tests can't see it) but
// `#[doc(hidden)]` on the module keeps it out of the public docs.
#[doc(hidden)]
pub mod test_helpers;

// ---------------------------------------------------------------------------
// Unit tests — pure helpers.  End-to-end HTTP round-trips live in
// `crates/dyson/tests/http_controller.rs` so they can bind a port.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // The embedded bundle is part of the binary's contract.  Filenames
    // are hashed by Vite, so these tests verify shape — index.html at
    // the root, at least one JS chunk, at least one CSS chunk — rather
    // than specific paths.  Frontend-facing regressions live in
    // crates/dyson/src/controller/http/web/src/__tests__/ and run
    // under `npm test` (invoked by build.rs as part of `npm run build`).

    #[test]
    fn embedded_bundle_serves_root() {
        let (bytes, ct) = assets::lookup("/").expect("/ must serve index.html");
        assert!(ct.starts_with("text/html"));
        assert!(!bytes.is_empty());
        let body = std::str::from_utf8(bytes).unwrap();
        assert!(
            body.contains("id=\"root\""),
            "index.html must mount React at #root"
        );
    }

    #[test]
    fn embedded_bundle_has_js_chunk_and_inlined_css() {
        // CSS is inlined into index.html by the dyson-inline-css Vite
        // plugin — that's what lets us skip the render-blocking CSS
        // round-trip on cold paint.  So the contract here is (a) a JS
        // chunk exists and (b) the HTML carries the stylesheet rules
        // directly, NOT as a separate .css asset.  Checked the way a
        // browser sees it: follow index.html's references through `lookup`.
        let (html_bytes, _) = assets::lookup("/").expect("/ must serve index.html");
        let html = std::str::from_utf8(html_bytes).unwrap();
        let entry_js = html
            .split("src=\"")
            .skip(1)
            .filter_map(|rest| rest.split('"').next())
            .find(|src| src.ends_with(".js"))
            .expect("index.html must reference a JS entry chunk");
        let (_, js_ct) = assets::lookup(entry_js).expect("JS entry chunk must be embedded");
        assert!(js_ct.starts_with("application/javascript"));
        assert!(
            !html.contains("rel=\"stylesheet\""),
            "CSS should be inlined into index.html, not shipped as a separate chunk"
        );
        assert!(
            html.contains("<style>") && html.contains(":root"),
            "index.html must carry the inlined stylesheet"
        );
    }

    // JS-side regression checks live in
    // crates/dyson/src/controller/http/web/src/__tests__/regression.test.js
    // and run under vitest via `npm test`.  build.rs chains `npm run
    // build` into the cargo build, so a failing frontend test fails
    // `cargo build` too.
}

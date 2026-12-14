// ===========================================================================
// HTTP controller — runtime state + per-chat handle + cross-controller sink.
//
// `HttpState` is the single shared object every route reads from and
// every per-turn `SseOutput` writes into.  It owns: the live `Settings`
// snapshot (RwLock so the program-level hot-reload task can swap in
// fresh values), the inbound auth, the chat-history backend, the
// feedback store, the FIFO file/artefact stores, the activity
// registry, and the per-chat `ChatHandle`s with their broadcast
// channels.
//
// `BrowserArtefactSink` is the cross-controller hook: when a Telegram
// turn calls `Output::send_file`, the controller calls
// `HttpState::publish_file_as_artefact` which mirrors the file into
// the same store the agent's own `send_file` uses and (best-effort)
// broadcasts a live SSE event if a browser is currently subscribed.
//
// ─── Lock topology ─────────────────────────────────────────────────────────
//
// | Field                        | Lock kind          | Acquired from        | Held while                                     |
// |------------------------------|--------------------|----------------------|------------------------------------------------|
// | `settings`                   | `std::RwLock`      | reads + hot-reload   | a short read or a swap                         |
// | `chats`                      | `tokio::Mutex`     | every API request    | a single map insert/get/clone                  |
// | `order`                      | `tokio::Mutex`     | list / mint / delete | one Vec mutation                               |
// | `files`                      | `std::Mutex`       | sync `Output::send_file` | HashMap put/get + Vec push                  |
// | `artefacts`                  | `std::Mutex`       | sync `Output::send_artefact` + list/get | HashMap put/get + Vec push        |
// | `runtime_model`              | `std::Mutex`       | `post_model`, `turns`| one typed provider/model selection swap/clone  |
// | `sse_tickets`                | `std::Mutex`       | mint + consume       | HashMap insert/remove                          |
// | `titles`                     | `std::Mutex`       | conversations list   | HashMap insert/get                             |
// | `quiesced`                   | `AtomicBool`       | admin + turns        | zero-lock snapshot/turn admission latch        |
// | `ChatHandle.agent`           | `tokio::Mutex`     | one turn at a time   | the entire turn (`Agent::run` is `&mut self`)  |
// | `ChatHandle.reloader`        | `tokio::Mutex`     | one turn at a time   | a `check()` + optional rebuild                 |
// | `ChatHandle.cancel`          | `tokio::Mutex`     | turn start + cancel  | one `Option<CancellationToken>` swap           |
// | `ChatHandle.replay`          | `std::Mutex`       | every emit + every reconnect | one `VecDeque` push or scan            |
//
// All `std::Mutex` callers recover from poisoning via `into_inner()`
// — a previous panic-while-holding-lock leaves the wrapped value
// well-formed; silently skipping on `Err` would permanently disable
// the cache for the rest of the process.
// ===========================================================================

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use tokio::sync::{Mutex, broadcast};
use tokio_util::sync::CancellationToken;

use crate::agent::Agent;
use crate::auth::Auth;
use crate::config::{ActiveProvider, Settings};
use crate::feedback::FeedbackStore;
use crate::util::resolve_tilde;
use dyson_core::message::Message;
use dyson_persistence::ChatHistory;

use super::ClientRegistry;
use super::artifact_export::{MAX_EXPORT_FILE_BYTES, MAX_LEGACY_INGEST_BYTES};
use super::stores::{ArtefactEntry, ArtefactStore, FileBody, FileEntry, FileStore, max_file_id};
use super::wire::{AuthMode, SseEvent};

/// One pending POST /turn that arrived while a turn was already running.
///
/// Stored verbatim (the base64 attachment payload is what the wire
/// already carries) so persistence is trivial and there's no decode/
/// re-encode round-trip on the queue path.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct QueuedTurn {
    pub(crate) prompt: String,
    #[serde(default)]
    pub(crate) attachments: Vec<QueuedAttachment>,
    #[serde(default)]
    pub(crate) provider: Option<String>,
    #[serde(default)]
    pub(crate) model: Option<String>,
    #[serde(default)]
    pub(crate) queue_mode: Option<String>,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct QueuedAttachment {
    pub(crate) mime_type: String,
    #[serde(default)]
    pub(crate) name: Option<String>,
    pub(crate) data_base64: String,
}

/// Runtime model switch selected through the HTTP controller.
///
/// This intentionally is not a tuple: every consumer must go through the
/// same validation and settings-application path, so an unknown provider
/// cannot silently fall back to the registry default.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RuntimeModelSelection {
    provider: String,
    model: String,
}

impl RuntimeModelSelection {
    pub(crate) fn new(
        provider: impl Into<String>,
        model: impl Into<String>,
    ) -> Result<Self, String> {
        let provider = provider.into().trim().to_string();
        let model = model.into().trim().to_string();
        if provider.is_empty() {
            return Err("provider must not be empty".to_string());
        }
        if model.is_empty() {
            return Err("model must not be empty".to_string());
        }
        Ok(Self { provider, model })
    }

    pub(crate) fn provider(&self) -> &str {
        &self.provider
    }

    pub(crate) fn model(&self) -> &str {
        &self.model
    }

    pub(crate) fn apply_to_settings(&self, settings: &mut Settings) -> Result<(), String> {
        let pc = settings
            .providers
            .get(&self.provider)
            .ok_or_else(|| format!("unknown provider '{}'", self.provider))?;
        settings.agent.provider = pc.provider_type.clone();
        settings.agent.api_key = pc.api_key.clone();
        settings.agent.base_url = pc.base_url.clone();
        settings.agent.model = self.model.clone();
        settings.active_provider = ActiveProvider::new(self.provider.clone(), self.model.clone());
        Ok(())
    }
}

/// Outcome of an enqueue attempt.
pub(crate) enum EnqueueResult {
    Queued { position: usize },
    Full,
}

/// Maximum queued POSTs per chat before falling back to 409.  At
/// MAX_TURN_BODY=25 MiB per turn this caps a single chat's queue at
/// ~400 MiB resident worst case, which is fine for the deployment
/// scale.  When full the controller still rejects with 409 so the
/// SPA can surface backpressure to the user.
pub(crate) const QUEUE_CAP: usize = 16;

/// Per-chat handle.  Agent built lazily on first turn so that listing chats
/// or creating an empty one is cheap.
pub(crate) struct ChatHandle {
    title: std::sync::RwLock<String>,
    /// The chat's id.  Carried on the handle so persistence helpers
    /// (queue, future state) don't need it threaded from the call site.
    pub(crate) chat_id: String,
    /// Resolved on-disk path for the persisted queue, or `None` when
    /// `data_dir` is unset (memory-only deployment).
    pub(crate) queue_path: Option<PathBuf>,
    /// Pending turns accumulated while `busy=true`.  Drained at the end
    /// of the in-flight turn and coalesced into one `agent.run()` call.
    /// `std::Mutex` because the lock is only held for VecDeque ops.
    pub(crate) queued: std::sync::Mutex<std::collections::VecDeque<QueuedTurn>>,
    /// Agent — `None` until first turn, then populated.  Behind tokio Mutex
    /// because `Agent::run` requires `&mut self` and turns are serialised
    /// per chat.
    pub(crate) agent: Mutex<Option<Agent>>,
    /// Workspace mtime watcher — built alongside the agent on first turn.
    /// Before each turn we call `check()` and rebuild the cached agent
    /// when the workspace changed on disk.  Without this, a skill written
    /// by `SelfImprovementDream` or a manual edit to `MEMORY.md` /
    /// `SOUL.md` is invisible until the chat is deleted or the process
    /// restarts — the terminal controller has the same wiring via
    /// `check_and_reload_agent`, but HTTP caches one agent per chat for
    /// the lifetime of the chat so the rebuild has to fire here instead.
    /// Config (`dyson.json`) reloads are already handled by
    /// `subscribe_settings_updates` updating `state.settings`, so this
    /// reloader only watches the workspace directory.
    pub(crate) reloader: Mutex<Option<crate::config::hot_reload::HotReloader>>,
    /// Broadcast channel for SSE subscribers.  Capacity 4096 — a slow
    /// subscriber that lags by more than that will see "lag" gaps in
    /// the live stream, but the rolling replay buffer below is the
    /// authoritative recovery path so nothing is permanently lost as
    /// long as the buffer cap covers the disconnect window.
    pub(crate) events: broadcast::Sender<SseEvent>,
    /// Rolling buffer of the most recent `RING_CAP` events tagged
    /// with monotonic ids.  A reconnecting EventSource passes
    /// `Last-Event-ID: <n>` and we replay everything with id > n
    /// before attaching the live broadcast subscriber.  Behind a
    /// `std::sync::Mutex` because every emit takes the lock and the
    /// critical section is a single VecDeque push.  Wrapped in
    /// `Arc` so per-turn `SseOutput` can clone a handle and push
    /// without re-locking the chats map.
    pub(crate) replay: Arc<std::sync::Mutex<EventRing>>,
    /// Cancellation token shared with the running turn (if any).
    pub(crate) cancel: Mutex<Option<CancellationToken>>,
    /// `true` while a turn is in flight.
    pub(crate) busy: std::sync::atomic::AtomicBool,
    /// Instant of the last turn activity on this chat.  Drives idle
    /// eviction of the cached `agent` (see
    /// [`HttpState::evict_idle_agents`]) — without it, every chat ever
    /// opened kept its full in-memory history (including restored
    /// base64 images) resident until deletion or restart.
    pub(crate) last_used: std::sync::Mutex<std::time::Instant>,
}

mod event_ring;
pub(crate) use event_ring::EventRing;

#[cfg(test)]
mod ring_tests;

impl ChatHandle {
    /// Create an empty handle — does not touch disk.
    ///
    /// Call sites that have a `data_dir` should follow up with
    /// `hydrate_queue_from_disk()` so any queued turns persisted by a
    /// previous process are picked up.
    pub(crate) fn new(chat_id: String, title: String, data_dir: Option<&std::path::Path>) -> Self {
        let (tx, _) = broadcast::channel(4096);
        let queue_path = data_dir.map(|d| d.join(&chat_id).join("queue.json"));
        Self {
            title: std::sync::RwLock::new(title),
            chat_id,
            queue_path,
            queued: std::sync::Mutex::new(std::collections::VecDeque::new()),
            agent: Mutex::new(None),
            reloader: Mutex::new(None),
            events: tx,
            replay: Arc::new(std::sync::Mutex::new(EventRing::new())),
            cancel: Mutex::new(None),
            busy: std::sync::atomic::AtomicBool::new(false),
            last_used: std::sync::Mutex::new(std::time::Instant::now()),
        }
    }

    /// Record turn activity for idle-eviction accounting.
    pub(crate) fn touch(&self) {
        let mut guard = self
            .last_used
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = std::time::Instant::now();
    }

    /// How long since the last recorded turn activity.
    pub(crate) fn idle_for(&self) -> std::time::Duration {
        self.last_used
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .elapsed()
    }

    pub(crate) fn title(&self) -> String {
        match self.title.read() {
            Ok(g) => g.clone(),
            Err(p) => p.into_inner().clone(),
        }
    }

    pub(crate) fn set_title(&self, title: String) {
        match self.title.write() {
            Ok(mut g) => *g = title,
            Err(p) => *p.into_inner() = title,
        }
    }

    /// Read the persisted queue from disk and replace the in-memory
    /// VecDeque.  Idempotent and safe to call before any push/pop —
    /// gracefully handles a missing or malformed file by leaving the
    /// queue empty.
    pub(crate) async fn hydrate_queue_from_disk(&self) {
        let Some(path) = &self.queue_path else { return };
        let bytes = match tokio::fs::read(path).await {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            Err(e) => {
                tracing::warn!(error = %e, chat_id = %self.chat_id, "failed to read queued turns from disk");
                return;
            }
        };
        match serde_json::from_slice::<Vec<QueuedTurn>>(&bytes) {
            Ok(items) => {
                let mut q = self.queued.lock().unwrap_or_else(|p| p.into_inner());
                *q = items.into();
            }
            Err(e) => {
                tracing::warn!(error = %e, chat_id = %self.chat_id, "queued turns file malformed; ignoring")
            }
        }
    }

    /// Push one turn into the queue and persist.  Returns the
    /// 1-indexed position (`Queued{1}` is the next to drain) or
    /// `Full` when the cap is hit.
    pub(crate) async fn enqueue_turn(&self, turn: QueuedTurn) -> EnqueueResult {
        let position = {
            let mut q = self.queued.lock().unwrap_or_else(|p| p.into_inner());
            if q.len() >= QUEUE_CAP {
                return EnqueueResult::Full;
            }
            q.push_back(turn);
            q.len()
        };
        self.persist_queue().await;
        EnqueueResult::Queued { position }
    }

    /// Drain every queued turn and persist (deletes the file when
    /// empty).  Returns the drained turns in FIFO order.
    pub(crate) async fn drain_queued_turns(&self) -> Vec<QueuedTurn> {
        let drained: Vec<_> = {
            let mut q = self.queued.lock().unwrap_or_else(|p| p.into_inner());
            q.drain(..).collect()
        };
        if !drained.is_empty() {
            self.persist_queue().await;
        }
        drained
    }

    /// Admit queued text-only turns while a tool-using agent turn is
    /// still running.  This preserves the pre-existing default queue
    /// behavior: plain text queued during a run is visible to the next
    /// LLM iteration after the current tool batch.  Attachment turns
    /// remain queued for the existing end-of-turn path because resolving
    /// media belongs to `Agent::run_with_attachments`, not this
    /// controller-side queue.
    pub(crate) async fn admit_text_only_queued_turns<F>(
        &self,
        mut admit: F,
    ) -> dyson_core::error::Result<usize>
    where
        F: FnMut(Message) -> dyson_core::error::Result<()>,
    {
        let candidates = {
            let mut q = self.queued.lock().unwrap_or_else(|p| p.into_inner());
            let mut candidates = Vec::new();
            while q.front().is_some_and(|turn| {
                turn.attachments.is_empty() && Self::admits_mid_turn(turn.queue_mode.as_deref())
            }) {
                if let Some(turn) = q.pop_front() {
                    candidates.push(turn);
                }
            }
            candidates
        };
        if candidates.is_empty() {
            return Ok(0);
        }
        self.persist_queue().await;

        let mut admitted = 0usize;
        for turn in &candidates {
            if let Err(err) = admit(Message::user(&turn.prompt)) {
                if admitted < candidates.len() {
                    self.requeue_front(candidates[admitted..].to_vec()).await;
                }
                return Err(err);
            }
            admitted += 1;
        }
        Ok(admitted)
    }

    async fn requeue_front(&self, mut turns: Vec<QueuedTurn>) {
        if turns.is_empty() {
            return;
        }
        {
            let mut q = self.queued.lock().unwrap_or_else(|p| p.into_inner());
            while let Some(turn) = turns.pop() {
                q.push_front(turn);
            }
        }
        self.persist_queue().await;
    }

    fn admits_mid_turn(queue_mode: Option<&str>) -> bool {
        matches!(queue_mode, None | Some("normal") | Some("next_tool_call"))
    }

    /// Drop every queued turn without acting on them.  Used by `/clear`
    /// so a wiped chat doesn't resurrect prompts the user typed during
    /// the previous run.
    pub(crate) async fn clear_queued(&self) {
        let had_any = {
            let mut q = self.queued.lock().unwrap_or_else(|p| p.into_inner());
            let any = !q.is_empty();
            q.clear();
            any
        };
        if had_any {
            self.persist_queue().await;
        }
    }

    /// Snapshot the queue and write it to disk.  Deletes the file when
    /// the queue is empty so an empty queue + restart is observably
    /// the same as a fresh chat.
    async fn persist_queue(&self) {
        let Some(path) = &self.queue_path else { return };
        let snapshot: Vec<QueuedTurn> = {
            let q = self.queued.lock().unwrap_or_else(|p| p.into_inner());
            q.iter().cloned().collect()
        };
        if snapshot.is_empty() {
            remove_empty_queue_file(path, &self.chat_id).await;
            return;
        }
        if let Some(parent) = path.parent()
            && let Err(e) = tokio::fs::create_dir_all(parent).await
        {
            tracing::warn!(error = %e, chat_id = %self.chat_id, "failed to create queue dir");
            return;
        }
        write_queue_snapshot(path, &self.chat_id, &snapshot).await;
    }

    /// Emit an event: push into the rolling replay buffer (so a
    /// reconnect can replay it) AND broadcast to live subscribers
    /// (so any currently-connected EventSource sees it now).  The
    /// returned id is the monotonic event id used by SSE clients
    /// for `Last-Event-ID` resumption.
    pub(crate) fn emit(&self, evt: SseEvent) -> u64 {
        let id = {
            let mut ring = match self.replay.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            ring.push(evt.clone())
        };
        let _ = self.events.send(evt);
        id
    }

    /// Drop every entry from the replay ring.  Called by the turn
    /// dispatcher right after `Done` so a fresh `EventSource` opened
    /// for the next turn doesn't see the previous turn's events.
    /// See `EventRing::clear` for the bug this prevents.
    pub(crate) fn reset_replay(&self) {
        let mut ring = match self.replay.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        ring.clear();
    }
}

/// Controller-wide state.  `pub` only so `test_helpers::build_state`
/// can return an `Arc<HttpState>` from outside the crate's `tests/`
/// directory; the struct's fields stay private and the type is hidden
/// from public docs.
#[doc(hidden)]
pub struct HttpState {
    /// Live runtime settings.  Wrapped in a RwLock so the hot-reload
    /// task spawned in `HttpController::run` can swap in a fresh
    /// snapshot when `dyson.json` changes on disk — without this, a
    /// model added to the config file would never show up in the web
    /// UI's provider list (the /api/providers endpoint used to read
    /// from a frozen startup clone).  Reads are short (usually a
    /// field lookup or a clone); no observable lock contention.
    pub(crate) settings: std::sync::RwLock<Settings>,
    pub(crate) registry: Arc<ClientRegistry>,
    /// Inbound auth guard.  Every `/api/*` request is validated against
    /// this before `dispatch` routes it.  See `HttpAuthConfig`.
    pub(crate) auth: Arc<dyn Auth>,
    // Runtime configure must replace snapshot-era bootstrap authentication.
    pub(crate) runtime_http_auth: std::sync::RwLock<Option<Arc<dyn Auth>>>,
    /// Persistent ChatHistory if configured in `dyson.json`.  `None`
    /// means in-memory only.
    pub(crate) history: Option<Arc<dyn ChatHistory>>,
    /// Per-turn rating store, sharing the same directory as ChatHistory
    /// so feedback survives across sessions and is portable to the same
    /// place Telegram writes its ratings.
    pub(crate) feedback: Option<Arc<FeedbackStore>>,
    /// In-memory store for agent-produced files (image_generate output,
    /// exploit_builder PoCs, etc.).  The agent calls
    /// `Output::send_file(path)`; we slurp the bytes, mint an id, push
    /// an SSE `file` event with `/api/conversations/<chat>/files/<id>`, and serve it on GET.
    /// Shared with each per-turn `SseOutput` via Arc clone.  Uses
    /// `std::sync::Mutex` because Output trait methods are sync and the
    /// critical section is just a HashMap insert / get — fast enough
    /// to hold across the async boundary in `get_file`.
    pub(crate) files: Arc<std::sync::Mutex<FileStore>>,
    /// Monotonic id source for entries in `files`.  Atomic so multiple
    /// concurrent turns can mint without locking the store.
    pub(crate) file_id: Arc<std::sync::atomic::AtomicU64>,
    /// In-memory store for agent-produced artefacts (security-review
    /// reports, etc.).  The HTTP controller stamps each artefact with
    /// the chat id on emission so `/api/conversations/<id>/artefacts`
    /// can filter; the body is served from `/api/conversations/<chat>/artefacts/<id>`.
    pub(crate) artefacts: Arc<std::sync::Mutex<ArtefactStore>>,
    pub(crate) artefact_id: Arc<std::sync::atomic::AtomicU64>,
    /// Root directory for on-disk persistence of agent-produced files
    /// and artefacts.  Derived from `chat_history.connection_string`
    /// when that backend is in use — this way files/artefacts survive
    /// controller restarts and are reachable from every browser
    /// profile pointed at this instance.  `None` means memory-only
    /// (the FIFO eviction still bounds memory).
    pub(crate) data_dir: Option<PathBuf>,
    /// Per-chat registry of running / recently-finished tool activity
    /// (subagents today; other lanes later).  Backs `/api/activity`
    /// and the Activity tab in the web UI.  Disk-backed via
    /// `{data_dir}/{chat_id}/activity.jsonl` so entries survive
    /// controller restarts.  UI-only side channel — never feeds any
    /// LLM prompt.
    pub(crate) activity: Arc<crate::controller::ActivityRegistry>,
    pub(crate) chats: Mutex<HashMap<String, Arc<ChatHandle>>>,
    /// Insertion order so the UI can render a stable list.
    pub(crate) order: Mutex<Vec<String>>,
    pub(crate) next_id: std::sync::atomic::AtomicU64,
    /// Path to `dyson.json` resolved from `--config` / default at
    /// startup.  `None` when Dyson was launched without a config on
    /// disk (in-memory-only scenario).  Used by `post_model` to
    /// persist the operator's model choice across restarts — Telegram
    /// already does this, and without the HTTP side participating the
    /// web UI's choice got silently reverted the next time the
    /// process rebuilt an agent from settings.
    pub(crate) config_path: Option<PathBuf>,
    /// In-memory override for the selected provider/model applied to any
    /// agent built after `post_model` has run — `state.settings` is a
    /// frozen snapshot from startup, so without this override a new
    /// conversation (and any first-use agent build) would reuse the
    /// startup model.  Cleared on process restart — the persisted
    /// `dyson.json` write is what carries the choice across restarts.
    pub(crate) runtime_model: std::sync::Mutex<Option<RuntimeModelSelection>>,
    /// Public auth-mode summary the frontend needs to bootstrap an
    /// auth code flow.  Surfaced via `/api/auth/config` (unauth-
    /// enticated) and embedded in `WWW-Authenticate` on 401s when the
    /// mode is OIDC.  The real auth guard is `auth: Arc<dyn Auth>`;
    /// this is just the metadata required to drive a browser
    /// redirect, never used in the validation path.
    pub(crate) auth_mode: AuthMode,
    /// Enforce a Host-header allowlist of `{127.0.0.1, ::1, localhost}`
    /// for `/api/*` requests.  Set `true` only when the bind is
    /// loopback AND auth is `DangerousNoAuth` — that combination is
    /// vulnerable to DNS rebinding because a browser running on
    /// `attacker.example.com` (resolved to 127.0.0.1) can otherwise
    /// fire origin-bypassing requests at the API.  Reverse-proxy /
    /// bearer / OIDC deployments stay off the gate so the public Host
    /// the proxy presents (e.g. `dyson.example.com`) doesn't 421.
    pub(crate) loopback_only_host_check: bool,
    /// Single-user lock: if set, only callers whose authenticated
    /// identity matches are allowed to consume an SSE ticket (and,
    /// going forward, any other identity-gated surface).  Sourced
    /// from the OIDC `allowed_sub` config — the regular auth path
    /// already enforces it on `validate_request`, this is the
    /// counterpart for ticket-based requests that bypass that path.
    /// Wrapped in a `Mutex` so test hooks can swap the value into
    /// place after construction; production sets it once at start
    /// and never mutates.
    pub(crate) allowed_identity: std::sync::Mutex<Option<String>>,
    /// Cache of `(chat_id → first-user-text title)` so the
    /// `/api/conversations` list endpoint isn't `O(n)` history loads
    /// per call.  Populated on first hydration miss; invalidated on
    /// turn save when the first user message of a chat would have
    /// changed.  Not on disk: rebuilds on cold start with one load
    /// per chat.
    pub(crate) titles: std::sync::Mutex<HashMap<String, String>>,
    /// One-shot SSE tickets.  EventSource can't send headers, so the
    /// SPA exchanges its bearer for a single-use, short-lived ticket
    /// (`POST /api/auth/sse-ticket`) which the controller sets as an
    /// `HttpOnly; SameSite=Strict; Path=/api/conversations` cookie
    /// (`dyson_sse=<ticket>`).  Same-origin EventSource sends the
    /// cookie automatically; the dispatcher looks the ticket up here,
    /// removes it (single-use), and trusts the bound identity for
    /// that one request.  Cookie delivery replaces the older
    /// `?access_token=` query path — same ticket lifecycle, no URL
    /// surface to leak via proxy access logs / Referer.
    pub(crate) sse_tickets: std::sync::Mutex<HashMap<String, SseTicket>>,
    /// Live artefact-ingest target (URL + bearer).  `None` when swarm
    /// hasn't pushed one yet — `send_artefact` skips the push in
    /// that case.  Mutated only by the configure-push handler; cloned
    /// snapshot is taken on each emit so the lock window is tight.
    /// One shared `Arc` so per-turn `SseOutput` can clone a handle
    /// without re-locking the chats map.
    pub(crate) ingest: Arc<std::sync::Mutex<Option<IngestConfig>>>,
    /// Live Swarm artifact-export target (Swarm origin + `pt_` proxy bearer).
    /// Populated by `/api/admin/configure` from `proxy_base` / `proxy_token`
    /// (with origin fallback to `ingest_url`) and used by `send_artefact`
    /// when a body exceeds the 256 KiB inline threshold.
    pub(crate) export: Arc<std::sync::Mutex<Option<ExportConfig>>>,
    /// `true` when the HTTP listener terminates TLS itself.  Drives
    /// the `Secure` cookie attribute on the SSE ticket cookie so
    /// browsers refuse to send it over plain HTTP.  Loopback dev
    /// (`dangerous_no_tls`) sets this to `false` so the cookie is
    /// still usable on `http://127.0.0.1:7878`.
    pub(crate) tls_enabled: bool,
    /// Swarm latches this via `/api/admin/quiesce` before it captures
    /// the instance's state for a rotation. New `/turn` requests are
    /// refused while true so no fresh transcript write lands after the
    /// capture moment and disappears during the swap.
    pub(crate) quiesced: std::sync::atomic::AtomicBool,
    /// Immutable boot-time cyber mode flag (`SWARM_CYBER=1` / `settings.cyber.enabled`).
    /// Used by `/api/admin/configure` to refuse any mismatched `cyber` push, and
    /// by provider-auth / model-switch / tool gates.
    pub(crate) boot_cyber: bool,
    /// Dyson Cyber runtime subsystems (runs, ledger, terminals, peer guard,
    /// launcher files, forwarder upstream). `None` whenever cyber mode is off.
    pub(crate) cyber: Option<Arc<crate::cyber::CyberRuntime>>,
}

/// Live-ticket ceiling; the oldest are evicted past it.
pub(crate) const MAX_SSE_TICKETS: usize = 1024;

/// Stored per-ticket: the bound identity (so we can attach it on
/// validation) and the wall-clock expiry.  TTL is 30s — long enough
/// to round-trip a fetch + open an EventSource even on slow links,
/// short enough that a leak is bounded.
#[derive(Clone)]
pub(crate) struct SseTicket {
    pub(crate) identity: String,
    pub(crate) expires_at: std::time::Instant,
}

/// Per-process artefact-ingest target.  Pushed by swarm via
/// `/api/admin/configure` (the process may start without the
/// matching `SWARM_INGEST_*` env vars — same reason the
/// `proxy_token` / `proxy_base` configure-push exists).
///
/// Read by `SseOutput::send_artefact` on every emit; missing fields
/// (URL or token empty) signal "ingest disabled" and the push is
/// skipped.  None on a fresh boot before the first configure-push.
#[derive(Clone)]
pub(crate) struct IngestConfig {
    pub(crate) url: String,
    pub(crate) token: String,
}

impl std::fmt::Debug for IngestConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IngestConfig")
            .field("url", &self.url)
            .field("token", &"[REDACTED]")
            .finish()
    }
}

/// Per-process Swarm brokered-export target (`pt_` proxy bearer + Swarm origin).
///
/// Populated by `/api/admin/configure` from the existing `proxy_base` and
/// `proxy_token` fields (falling back to `ingest_url` for the origin when
/// `proxy_base` is omitted). Read by `SseOutput::send_artefact` for bodies
/// larger than the 256 KiB inline threshold.
#[derive(Clone)]
pub(crate) struct ExportConfig {
    /// Scheme + host (+ optional non-default port), e.g. `https://swarm.example`.
    pub(crate) origin: String,
    /// Per-instance `pt_<32hex>` proxy bearer.
    pub(crate) token: String,
}

impl std::fmt::Debug for ExportConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExportConfig")
            .field("origin", &self.origin)
            .field("token", &"[REDACTED]")
            .finish()
    }
}

/// Extract the `scheme://host[:port]` origin from an HTTP(S) URL.
pub(crate) fn origin_from_url(raw: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(raw.trim()).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host().is_none() {
        return None;
    }
    let origin = parsed.origin().ascii_serialization();
    (origin != "null").then_some(origin)
}

mod ids;
pub(crate) use ids::max_chat_id_n;
use ids::{advance_counter, artefact_id_from_name, chat_id_n, file_id_from_name};

impl HttpState {
    pub(crate) fn auth_snapshot(&self) -> Arc<dyn Auth> {
        self.runtime_http_auth
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .unwrap_or_else(|| self.auth.clone())
    }

    pub(crate) fn effective_auth_mode(&self) -> AuthMode {
        if self
            .runtime_http_auth
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
        {
            AuthMode::SwarmBearer
        } else {
            self.auth_mode.clone()
        }
    }

    pub(crate) fn install_http_auth(&self, auth: Arc<dyn Auth>) {
        let mut current = self
            .runtime_http_auth
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *current = Some(auth);
        self.sse_tickets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }

    pub(crate) fn mint_current_auth_ticket(
        &self,
        auth: &Arc<dyn Auth>,
        identity: &str,
    ) -> Option<String> {
        let current = self
            .runtime_http_auth
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !Arc::ptr_eq(auth, current.as_ref().unwrap_or(&self.auth)) {
            return None;
        }
        // Hold the auth read guard through mint: installation takes auth then
        // tickets in the same order, so old-auth tickets cannot survive a swap.
        Some(self.mint_sse_ticket(identity))
    }

    // Constructor shape mirrors the controller's startup pipeline 1:1 —
    // every arg is a distinct lifetime-bound dependency.  A builder would
    // hide that, not simplify it.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        settings: Settings,
        registry: Arc<ClientRegistry>,
        history: Option<Arc<dyn ChatHistory>>,
        feedback: Option<Arc<FeedbackStore>>,
        auth: Arc<dyn Auth>,
        auth_mode: AuthMode,
        config_path: Option<PathBuf>,
        loopback_only_host_check: bool,
        allowed_identity: Option<String>,
        tls_enabled: bool,
    ) -> Self {
        // Piggy-back on the ChatHistory directory so artefacts / files /
        // chats / ratings all live in one place on disk.  Memory-only
        // deployments (no chat_history backend) stay in memory.
        let data_dir = if history.is_some() {
            Some(resolve_tilde(
                settings.chat_history.connection_string.expose(),
            ))
        } else {
            None
        };

        let files = FileStore::default();
        let mut artefacts = ArtefactStore::default();
        let mut file_next: u64 = 1;
        let mut artefact_next: u64 = 1;
        let mut chat_next: u64 = 1;
        if let Some(dir) = data_dir.as_ref() {
            file_next = max_file_id(dir).saturating_add(1);
            artefact_next = artefacts.hydrate_from_disk(dir).saturating_add(1);
            chat_next = max_chat_id_n(dir, &artefacts).saturating_add(1);
        }

        let activity = Arc::new(crate::controller::ActivityRegistry::new(data_dir.clone()));
        let boot_cyber = settings.cyber.enabled;

        Self {
            settings: std::sync::RwLock::new(settings),
            registry,
            auth,
            runtime_http_auth: std::sync::RwLock::new(None),
            history,
            feedback,
            files: Arc::new(std::sync::Mutex::new(files)),
            file_id: Arc::new(std::sync::atomic::AtomicU64::new(file_next)),
            artefacts: Arc::new(std::sync::Mutex::new(artefacts)),
            artefact_id: Arc::new(std::sync::atomic::AtomicU64::new(artefact_next)),
            data_dir,
            activity,
            chats: Mutex::new(HashMap::new()),
            order: Mutex::new(Vec::new()),
            next_id: std::sync::atomic::AtomicU64::new(chat_next),
            config_path,
            runtime_model: std::sync::Mutex::new(None),
            auth_mode,
            loopback_only_host_check,
            sse_tickets: std::sync::Mutex::new(HashMap::new()),
            tls_enabled,
            titles: std::sync::Mutex::new(HashMap::new()),
            allowed_identity: std::sync::Mutex::new(allowed_identity),
            // Unset until /api/admin/configure installs Swarm's ingest
            // URL and token; a non-Swarm Dyson never gets one.
            ingest: Arc::new(std::sync::Mutex::new(None)),
            // Unset until /api/admin/configure installs Swarm's proxy_base
            // and proxy_token.
            export: Arc::new(std::sync::Mutex::new(None)),
            quiesced: std::sync::atomic::AtomicBool::new(false),
            boot_cyber,
            cyber: None,
        }
    }

    pub(crate) fn with_cyber(mut self, cyber: Arc<crate::cyber::CyberRuntime>) -> Self {
        self.boot_cyber = true;
        self.cyber = Some(cyber);
        self
    }

    pub(crate) fn cyber_enabled(&self) -> bool {
        self.boot_cyber || self.cyber.is_some()
    }

    pub(crate) fn is_quiesced(&self) -> bool {
        self.quiesced.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub(crate) fn unquiesce(&self) {
        self.quiesced
            .store(false, std::sync::atomic::Ordering::SeqCst);
    }

    /// Swarm replays durable files after the HTTP state has already been
    /// constructed, so startup scans cannot see those restored ids.  Bump
    /// the live counters as each accepted state file lands to keep future
    /// chat/file/artefact ids globally unique for the process.
    pub(crate) fn observe_replayed_state_file(&self, namespace: &str, rel_path: &str) {
        if namespace != "chats" {
            return;
        }
        let parts: Vec<&str> = rel_path.split('/').filter(|p| !p.is_empty()).collect();
        if let Some(first) = parts.first().copied()
            && let Some(n) = chat_id_n(first)
        {
            advance_counter(&self.next_id, n.saturating_add(1));
        }

        match parts.as_slice() {
            ["files", name] => {
                if let Some(n) = file_id_from_name(name) {
                    advance_counter(&self.file_id, n.saturating_add(1));
                }
            }
            [_, "files", name] => {
                if let Some(n) = file_id_from_name(name) {
                    advance_counter(&self.file_id, n.saturating_add(1));
                }
            }
            [_, "artefacts", name] => {
                if let Some(n) = artefact_id_from_name(name) {
                    advance_counter(&self.artefact_id, n.saturating_add(1));
                }
            }
            _ => {}
        }
    }

    /// Evict cached per-chat agents that have been idle longer than
    /// `max_idle`.  The agent is dropped (freeing its full in-memory
    /// history, including any restored base64 images); the next turn for
    /// that chat rebuilds it transparently from the on-disk transcript
    /// (the `guard.is_none()` branch of the turn dispatcher).
    ///
    /// Only chats with no active turn are considered: `busy` gates
    /// admission, and `try_lock` skips any agent a racing turn already
    /// holds.  Returns the number of agents evicted.
    pub(crate) async fn evict_idle_agents(&self, max_idle: std::time::Duration) -> usize {
        let handles: Vec<Arc<ChatHandle>> = self.chats.lock().await.values().cloned().collect();
        let mut evicted = 0usize;
        for handle in handles {
            if handle.busy.load(std::sync::atomic::Ordering::SeqCst) {
                continue;
            }
            if handle.idle_for() < max_idle {
                continue;
            }
            let Ok(mut guard) = handle.agent.try_lock() else {
                continue; // a turn is racing us — leave it alone
            };
            // Re-check busy under the agent lock: a POST that latched
            // busy between our first check and try_lock is now blocked
            // on this very lock and expects the agent state it left.
            if handle.busy.load(std::sync::atomic::Ordering::SeqCst) {
                continue;
            }
            if guard.take().is_some() {
                evicted += 1;
                tracing::info!(chat_id = %handle.chat_id, "evicted idle per-chat agent");
            }
        }
        evicted
    }

    pub(crate) async fn in_flight_chats(&self) -> u32 {
        let chats = self.chats.lock().await;
        let count = chats
            .values()
            .filter(|h| h.busy.load(std::sync::atomic::Ordering::SeqCst))
            .count();
        u32::try_from(count).unwrap_or(u32::MAX)
    }

    pub(crate) async fn try_quiesce(&self) -> u32 {
        self.quiesced
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let in_flight = self.in_flight_chats().await;
        if in_flight != 0 {
            self.unquiesce();
        }
        in_flight
    }

    /// Mint a one-shot SSE ticket bound to `identity`.  Returns the
    /// opaque token string the caller hands to the SPA.  The ticket
    /// expires after 30 seconds; expired entries are pruned lazily
    /// here so the map can't grow without bound when the SPA fetches
    /// tickets it never uses.
    pub(crate) fn mint_sse_ticket(&self, identity: &str) -> String {
        // 24 random bytes → 32 base64 chars.  Plenty of entropy and
        // shorter than a UUID for URL ergonomics.
        use rand::RngExt;
        let mut buf = [0u8; 24];
        rand::rng().fill(&mut buf);
        use base64::Engine;
        let token = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(buf);
        let now = std::time::Instant::now();
        let entry = SseTicket {
            identity: identity.to_string(),
            expires_at: now + std::time::Duration::from_secs(30),
        };
        let mut guard = match self.sse_tickets.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        // Lazy prune — drop everything that's already expired.
        guard.retain(|_, e| e.expires_at > now);
        // Bound live tickets too: a client minting faster than the TTL
        // would otherwise grow the map without limit.  Every ticket has
        // the same TTL, so the soonest-expiring one is the oldest.
        while guard.len() >= MAX_SSE_TICKETS {
            let Some(oldest) = guard
                .iter()
                .min_by_key(|(_, e)| e.expires_at)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            guard.remove(&oldest);
        }
        guard.insert(token.clone(), entry);
        token
    }

    /// Single-use ticket consume: returns the bound identity if the
    /// token is present, unexpired, and (when the controller is
    /// locked via `allowed_identity`) the bound identity matches
    /// the lock.  Always removes the entry — even on expiry or
    /// identity-mismatch — so a single-use token can't be retried.
    pub(crate) fn consume_sse_ticket(&self, token: &str) -> Option<String> {
        // Drop the sse_tickets guard before acquiring allowed_identity:
        // any code path that takes both must walk the locks in the same
        // order, and this is the only site that touches both.  Holding
        // the ticket lock across an unrelated lock acquisition is the
        // classic recipe for a future deadlock when someone adds a
        // helper that takes them in the other order.
        let entry = {
            let mut guard = match self.sse_tickets.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            let entry = guard.remove(token)?;
            if entry.expires_at <= std::time::Instant::now() {
                return None;
            }
            entry
        };
        let allowed = match self.allowed_identity.lock() {
            Ok(g) => g.clone(),
            Err(p) => p.into_inner().clone(),
        };
        if let Some(allowed) = allowed
            && !dyson_common::util::ct_eq_str(&entry.identity, &allowed)
        {
            tracing::warn!(
                ticket_identity = %entry.identity,
                allowed,
                "SSE ticket bound to non-allowed identity rejected",
            );
            return None;
        }
        Some(entry.identity)
    }

    /// Mint a fresh chat id that doesn't collide with any existing chat
    /// (in-memory, rotated archive, or referenced by an artefact).
    /// `next_id` is primed at startup from the max `c-NNNN` ever seen
    /// on disk so freshly-minted ids never reuse a slot that still has
    /// artefact metadata tagged to it.
    pub(crate) async fn mint_id(&self) -> String {
        let mut tries: u32 = 0;
        loop {
            let n = self
                .next_id
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let id = format!("c-{n:04}");
            let chats = self.chats.lock().await;
            if chats.contains_key(&id) {
                tries += 1;
                // The startup scan should prime `next_id` past every
                // known chat, so collisions here are rare.  A
                // sustained streak suggests the scan missed a slot or
                // the counter wrapped — surface it once so it shows
                // up in logs without spamming on every iteration.
                if tries == 16 {
                    tracing::warn!(
                        tries,
                        next_id = n,
                        "mint_id: 16+ consecutive collisions — startup id scan may be incomplete"
                    );
                }
                continue;
            }
            return id;
        }
    }

    /// Test hook — returns the stored artefact body for `id` if the
    /// store has it loaded (memory cache or freshly rehydrated from
    /// disk).  Used by the integration test for the "disk-backed
    /// rehydration" scenario (see
    /// `tests/http_controller.rs::agent_artefact_round_trips_*`).
    #[doc(hidden)]
    pub fn artefacts_for_test(&self, id: &str) -> Option<String> {
        // Recover from poisoning: a previous holder that panicked still
        // left a valid `ArtefactStore` behind.  Skipping on Err would
        // silently disable this accessor for the rest of the process.
        let s = match self.artefacts.lock() {
            Ok(s) => s,
            Err(p) => p.into_inner(),
        };
        if let Some(entry) = s.items.get(id) {
            return Some(entry.content.clone());
        }
        drop(s);
        // Fall through to disk — simulates the first hit after a
        // restart where the in-memory index may not be populated.
        self.data_dir
            .as_ref()
            .and_then(|d| ArtefactStore::load_from_disk(d, id))
            .map(|e| e.content)
    }

    /// Test hook — returns the stored file bytes for `id` via the same
    /// memory-then-disk lookup chain that `GET /api/conversations/<chat>/files/:id` uses.
    /// Lets the refresh-regression test assert bytes survive controller
    /// restarts.
    #[doc(hidden)]
    pub fn file_bytes_for_test(&self, id: &str) -> Option<Vec<u8>> {
        let entry = {
            let s = match self.files.lock() {
                Ok(s) => s,
                Err(p) => p.into_inner(),
            };
            s.items.get(id).cloned()
        }
        .or_else(|| {
            self.data_dir
                .as_ref()
                .and_then(|d| FileStore::load_from_disk(d, id))
        })?;
        match entry.body {
            FileBody::Memory(b) => Some(b),
            FileBody::Disk { path, .. } => std::fs::read(path).ok(),
        }
    }

    /// Test hook — returns the `tool_use_id` stamped on an artefact
    /// entry, if one is set.  Used by the regression test that
    /// guarantees image_generate's image correlates back to its tool
    /// panel on refresh.
    #[doc(hidden)]
    pub fn artefact_tool_use_id_for_test(&self, id: &str) -> Option<String> {
        let s = match self.artefacts.lock() {
            Ok(s) => s,
            Err(p) => p.into_inner(),
        };
        s.items.get(id).and_then(|e| e.tool_use_id.clone())
    }

    /// Test hook — grants raw access to the configured `ChatHistory`
    /// so integration tests can seed transcripts directly, bypassing
    /// the agent loop.  `None` when the state was built without a
    /// history backend.
    #[doc(hidden)]
    pub fn history_for_test(&self) -> Option<Arc<dyn ChatHistory>> {
        self.history.clone()
    }

    /// Test hook — swap the live settings snapshot.  Lets the
    /// hot-reload regression test verify that a config change
    /// (e.g. a new model added to a provider) propagates through
    /// `/api/providers` without restarting the controller.  Also
    /// reloads the registry so the test mirrors the production
    /// hot-reload order used by `command::listen`.
    #[doc(hidden)]
    pub fn replace_settings_for_test(&self, settings: Settings) {
        self.registry.reload(&settings, None);
        let mut guard = match self.settings.write() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        *guard = settings;
    }

    /// Clone the live settings under a short read lock.  Callers that
    /// need more than one field should call this once — repeatedly
    /// re-acquiring the read guard is cheap but noisier.  Poisoned
    /// locks are recovered via `into_inner` because a writer that
    /// panicked mid-swap still leaves a valid `Settings` behind.
    /// `pub` for the test that asserts hot-reload propagates fresh
    /// settings into the snapshot path.
    #[doc(hidden)]
    pub fn settings_snapshot(&self) -> Settings {
        match self.settings.read() {
            Ok(g) => g.clone(),
            Err(p) => p.into_inner().clone(),
        }
    }

    /// Path to dyson.json resolved at startup.  None when launched
    /// without --config (in-memory only).  Used by the
    /// `/api/admin/configure` route to patch the agent's model list
    /// in-place; HotReloader watches this path and rebuilds the
    /// agent on the next turn.
    pub(crate) fn config_path(&self) -> Option<&std::path::Path> {
        self.config_path.as_deref()
    }

    /// Core of `BrowserArtefactSink::publish_file_as_artefact` — extracted
    /// so tests can exercise the put-in-store side without touching the
    /// trait-object bus.  Returns the minted `(file_id, artefact_id)` on
    /// success, `None` when the file couldn't be read.
    pub(crate) fn publish_file_as_artefact_impl(
        &self,
        chat_id: &str,
        path: &std::path::Path,
    ) -> Option<(String, String)> {
        let body = self.read_artefact_file_body(path)?;

        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("file")
            .to_string();
        let mime = super::responses::mime_for_extension(path);
        let inline_image = mime.starts_with("image/");
        let bytes_len = body.len();

        let (file_id, file_url) = self.store_published_file(chat_id, body, &mime, &name);

        let kind = if inline_image {
            dyson_core::message::ArtefactKind::Image
        } else {
            dyson_core::message::ArtefactKind::Other
        };
        let artefact_id = format!(
            "a{}",
            self.artefact_id
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        );
        let artefact_url = format!("/#/artefacts/{artefact_id}");
        let metadata = serde_json::json!({
            "file_url": file_url,
            "file_name": name,
            "bytes": bytes_len,
        });
        let entry = ArtefactEntry {
            chat_id: chat_id.to_string(),
            kind,
            title: name.clone(),
            // `content` holds the served URL rather than raw bytes —
            // matches `SseOutput::send_file`'s inline-image artefact
            // branch so the reader's image fallback kicks in for
            // anything with an `image/*` mime.
            content: file_url.clone(),
            mime_type: mime.clone(),
            metadata: Some(metadata.clone()),
            tool_use_id: None,
            created_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
        };
        if let Some(dir) = self.data_dir.as_ref() {
            ArtefactStore::persist_static(dir, &artefact_id, &entry);
        }
        let mut s = match self.artefacts.lock() {
            Ok(s) => s,
            Err(p) => p.into_inner(),
        };
        s.put(artefact_id.clone(), entry);
        drop(s);

        self.broadcast_published_artefact(
            chat_id,
            PublishedArtefactNotice {
                artefact_id: &artefact_id,
                kind,
                name,
                mime,
                file_url,
                artefact_url,
                inline_image,
                bytes_len,
                metadata,
            },
        );

        Some((file_id, artefact_id))
    }

    fn stat_artefact_file_len(&self, path: &std::path::Path) -> Option<u64> {
        // Files <= 25 MiB stay buffered in memory (preserving existing behavior).
        // Larger files stream directly from disk (up to MAX_EXPORT_FILE_BYTES when
        // Swarm export is configured; otherwise capped at 25 MiB to avoid serving
        // unbounded local files unexpectedly).
        let export_enabled = self
            .export
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some();
        let effective_cap = if export_enabled {
            MAX_EXPORT_FILE_BYTES
        } else {
            MAX_LEGACY_INGEST_BYTES
        };
        match std::fs::metadata(path) {
            Ok(m) if m.len() > effective_cap => {
                tracing::warn!(
                    path = %path.display(),
                    bytes = m.len(),
                    "file too large to publish as browser artefact",
                );
                None
            }
            Ok(m) => Some(m.len()),
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    path = %path.display(),
                    "stat failed — cannot publish browser artefact",
                );
                None
            }
        }
    }

    fn read_artefact_file_body(&self, path: &std::path::Path) -> Option<FileBody> {
        let file_len = self.stat_artefact_file_len(path)?;
        if file_len <= MAX_LEGACY_INGEST_BYTES {
            let bytes = match std::fs::read(path) {
                Ok(b) => b,
                Err(e) => {
                    tracing::warn!(
                        error = %e,
                        path = %path.display(),
                        "read failed — cannot publish browser artefact",
                    );
                    return None;
                }
            };
            Some(FileBody::Memory(bytes))
        } else {
            Some(FileBody::Disk {
                path: path.to_path_buf(),
                len: file_len,
            })
        }
    }

    fn store_published_file(
        &self,
        chat_id: &str,
        body: FileBody,
        mime: &str,
        name: &str,
    ) -> (String, String) {
        let bytes_len = body.len();
        let file_id = format!(
            "f{}",
            self.file_id
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        );
        let file_url = format!("/api/conversations/{chat_id}/files/{file_id}");
        let mut file_entry = FileEntry {
            body,
            mime: mime.to_string(),
            name: name.to_string(),
            chat_id: chat_id.to_string(),
        };
        if let Some(dir) = self.data_dir.as_ref()
            && let Some(persisted) = FileStore::persist_static(dir, &file_id, &file_entry)
            && matches!(file_entry.body, FileBody::Disk { .. })
        {
            file_entry.body = FileBody::Disk {
                path: persisted,
                len: bytes_len,
            };
        }
        // Recover from poisoning so a previous panicked holder doesn't
        // permanently stop the cache from accepting new entries (the
        // disk write above already happened, so a silent skip on Err
        // would orphan the bytes for in-process readers until restart).
        let mut s = match self.files.lock() {
            Ok(s) => s,
            Err(p) => p.into_inner(),
        };
        s.put(file_id.clone(), file_entry);
        drop(s);
        (file_id, file_url)
    }

    fn broadcast_published_artefact(&self, chat_id: &str, notice: PublishedArtefactNotice<'_>) {
        // Best-effort live SSE broadcast: if a browser is currently
        // subscribed to this chat, it sees the new file + artefact
        // without needing to re-list.  `try_lock` keeps us sync-safe
        // — a busy chats map just means the browser picks it up on
        // the next poll / reload.  Log when we miss the lock so a
        // sustained pattern of misses (live contention with the
        // /api/conversations list path) is observable.
        let chats_guard = match self.chats.try_lock() {
            Ok(g) => Some(g),
            Err(e) => {
                tracing::debug!(
                    error = %e,
                    chat_id,
                    "publish_file_as_artefact: chats try_lock missed; \
                     event will arrive on next browser poll"
                );
                None
            }
        };
        if let Some(guard) = chats_guard
            && let Some(handle) = guard.get(chat_id).cloned()
        {
            handle.emit(SseEvent::File {
                name: notice.name.clone(),
                mime_type: notice.mime,
                url: notice.file_url,
                inline_image: notice.inline_image,
                parent_tool_id: None,
            });
            handle.emit(SseEvent::Artefact {
                id: notice.artefact_id.to_string(),
                kind: notice.kind,
                title: notice.name,
                url: notice.artefact_url,
                bytes: usize::try_from(notice.bytes_len).unwrap_or(usize::MAX),
                metadata: Some(notice.metadata),
                parent_tool_id: None,
            });
        }
    }
}

struct PublishedArtefactNotice<'a> {
    artefact_id: &'a str,
    kind: dyson_core::message::ArtefactKind,
    name: String,
    mime: String,
    file_url: String,
    artefact_url: String,
    inline_image: bool,
    bytes_len: u64,
    metadata: serde_json::Value,
}

async fn remove_empty_queue_file(path: &std::path::Path, chat_id: &str) {
    if let Err(e) = tokio::fs::remove_file(path).await
        && e.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(error = %e, chat_id = %chat_id, "failed to remove empty queue file");
    }
}

async fn write_queue_snapshot(path: &std::path::Path, chat_id: &str, snapshot: &[QueuedTurn]) {
    match serde_json::to_vec(snapshot) {
        Ok(json) => {
            if let Err(e) = tokio::fs::write(path, json).await {
                tracing::warn!(error = %e, chat_id = %chat_id, "failed to persist queued turns");
            }
        }
        Err(e) => {
            tracing::warn!(error = %e, chat_id = %chat_id, "failed to serialize queued turns")
        }
    }
}

impl super::super::BrowserArtefactSink for HttpState {
    fn publish_file_as_artefact(&self, chat_id: &str, path: &std::path::Path) {
        let _ = self.publish_file_as_artefact_impl(chat_id, path);
    }
}

#[cfg(test)]
mod eviction_tests;

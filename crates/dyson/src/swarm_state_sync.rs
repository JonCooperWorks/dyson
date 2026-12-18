//! Swarm-mode background state mirror.
//!
//! In swarm mode the local filesystem is the live hot-cache projection
//! the agent edits, while swarm is the durable authority. This worker
//! scans selected durable state files, detects changes, and POSTs changed
//! bytes to the parent swarm where they are sealed under the owning user's
//! key.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use dyson_common::state_sync::{has_hidden_or_unclean_component, is_durable_state_path};
use dyson_cyber::ledger_hold::{LedgerHold, WAIT as LEDGER_HOLD_WAIT, fresh_restore_id};
use dyson_cyber_ledger::Receipt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const SYNC_INTERVAL: Duration = Duration::from_secs(5);
const MAX_SYNC_FILE_BYTES: u64 = 5 * 1024 * 1024;
/// Cyber mode cap (16 MiB, matching sidecar's `HOME_MAX_FILE` and Swarm's
/// 25 MiB base64 JSON envelope) so 8 MiB run reports and Strix/Mantis native
/// history projections are never silently skipped while ledger segments stay
/// well within cap at 256 KiB.
pub(crate) const CYBER_MAX_SYNC_FILE_BYTES: u64 = 16 * 1024 * 1024;
const CYBER_SEEN_FILE: &str = ".dyson-cyber-sync-seen.json";
const STATE_FILE_PATH: &str = "/v1/internal/state/file";
const MODEL_SELECTION_PATH: &str = "/v1/internal/model-selection";

/// Ceiling for the per-file transient-failure backoff so a file that hit a
/// long outage still gets retried a couple of times per hour.
const MAX_TRANSIENT_BACKOFF: Duration = Duration::from_secs(10 * 60);

/// Per-file exponential backoff after `failures` consecutive transient
/// (non-4xx) push failures: 2·interval, 4·interval, … capped.
fn transient_backoff(failures: u32) -> Duration {
    let factor = 2u32.saturating_pow(failures.min(16));
    (SYNC_INTERVAL * factor).min(MAX_TRANSIENT_BACKOFF)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StateSyncConfig {
    pub url: String,
    pub token: String,
}

#[derive(Clone, Debug)]
struct SyncRoot {
    namespace: &'static str,
    path: PathBuf,
}

static CONFIG: OnceLock<Arc<Mutex<Option<StateSyncConfig>>>> = OnceLock::new();
static STATUS: OnceLock<Arc<Mutex<StateSyncStatus>>> = OnceLock::new();
static CYBER_TRACKER: OnceLock<Arc<CyberSyncTracker>> = OnceLock::new();
type FlushReply = tokio::sync::oneshot::Sender<FlushResult>;
static FLUSH_TX: OnceLock<Mutex<Option<tokio::sync::mpsc::UnboundedSender<FlushReply>>>> =
    OnceLock::new();

#[derive(Clone, Debug, Default, Serialize, PartialEq, Eq)]
pub struct FlushResult {
    pub configured: bool,
    pub pushed: u64,
    pub failed: u64,
    pub diverged: Vec<String>,
    /// Files over the size cap, as `<namespace>/<path>`, sorted. They are
    /// not mirrored; Swarm shows them and does not count the box mirrored.
    pub oversize: Vec<String>,
    /// Seconds since the Unix epoch when the pass that produced this ended;
    /// 0 when no pass ran.
    pub last_pass_at: i64,
    pub fully_mirrored: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
struct RestoreRecord {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    restore_id: Option<String>,
    #[serde(default)]
    replaying: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct CyberSeenDisk {
    instance_id: String,
    #[serde(default)]
    receipts: BTreeMap<String, Receipt>,
    #[serde(default)]
    diverged: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    restore: Option<RestoreRecord>,
}

#[derive(Default)]
struct CyberSyncInner {
    workspace: Option<PathBuf>,
    instance_id: Option<String>,
    loaded: bool,
    /// Workspace-relative path -> SHA-256 receipt of last accepted upload.
    receipts: BTreeMap<String, Receipt>,
    /// Sync key (`"<ns>:<rel>"`) -> `"<ns>/<rel>"` for files Swarm refused
    /// with HTTP 409 Conflict.
    diverged: BTreeMap<String, String>,
    restore: RestoreRecord,
    not_applicable: bool,
    configured_since_start: bool,
}

/// Cyber-mode mirror durability tracker: upload receipts, 409 divergence list,
/// restore tracking, and the exclusive `replay.lock`/`replay.gen` ledger hold.
#[derive(Default)]
pub struct CyberSyncTracker {
    inner: Mutex<CyberSyncInner>,
    ledger_hold: Mutex<LedgerHold>,
}

impl CyberSyncTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn bind_workspace(&self, workspace: PathBuf, instance_id: Option<String>) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let changed = guard.workspace.as_ref() != Some(&workspace)
            || (instance_id.is_some() && guard.instance_id != instance_id);
        guard.workspace = Some(workspace.clone());
        if let Some(id) = instance_id.filter(|s| !s.trim().is_empty()) {
            guard.instance_id = Some(id);
        }
        if changed || !guard.loaded {
            Self::load_locked(&mut guard, &workspace);
        }
    }

    fn load_locked(guard: &mut CyberSyncInner, workspace: &Path) {
        guard.loaded = true;
        let path = workspace.join(CYBER_SEEN_FILE);
        let Ok(bytes) = std::fs::read(&path) else {
            return;
        };
        let Ok(disk) = serde_json::from_slice::<CyberSeenDisk>(&bytes) else {
            return;
        };
        let Some(expected_id) = guard.instance_id.as_deref().filter(|s| !s.is_empty()) else {
            return;
        };
        if disk.instance_id != expected_id {
            return;
        }
        guard.receipts = disk.receipts;
        guard.diverged = disk.diverged;
        if let Some(restore) = disk.restore {
            guard.restore = restore;
        }
    }

    fn save_locked(guard: &CyberSyncInner) {
        let Some(workspace) = guard.workspace.as_deref() else {
            return;
        };
        let Some(instance_id) = guard.instance_id.as_deref().filter(|s| !s.is_empty()) else {
            return;
        };
        let disk = CyberSeenDisk {
            instance_id: instance_id.to_owned(),
            receipts: guard.receipts.clone(),
            diverged: guard.diverged.clone(),
            restore: Some(guard.restore.clone()),
        };
        let Ok(bytes) = serde_json::to_vec(&disk) else {
            return;
        };
        let tmp = workspace.join(format!("{CYBER_SEEN_FILE}.tmp"));
        if std::fs::write(&tmp, &bytes).is_ok() {
            let _ = std::fs::rename(&tmp, workspace.join(CYBER_SEEN_FILE));
        }
    }

    pub fn record_accepted(&self, namespace: &str, key: &str, rel_path: &str, body: Option<&[u8]>) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.diverged.remove(key);
        if namespace == "workspace" {
            match body {
                Some(bytes) => {
                    let sha256 = hex::encode(Sha256::digest(bytes));
                    guard.receipts.insert(
                        rel_path.to_owned(),
                        Receipt {
                            len: bytes.len() as u64,
                            sha256,
                        },
                    );
                }
                None => {
                    guard.receipts.remove(rel_path);
                }
            }
        }
        Self::save_locked(&guard);
    }

    pub fn record_diverged(&self, namespace: &str, key: &str, rel_path: &str) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .diverged
            .insert(key.to_owned(), format!("{namespace}/{rel_path}"));
        Self::save_locked(&guard);
    }

    pub fn diverged_paths(&self) -> Vec<String> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut out: Vec<String> = guard.diverged.values().cloned().collect();
        out.sort();
        out.dedup();
        out
    }

    pub fn receipts_for_prefix(&self, prefix: &str) -> BTreeMap<String, Receipt> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .receipts
            .iter()
            .filter(|(path, _)| path.starts_with(prefix))
            .map(|(path, r)| (path.clone(), r.clone()))
            .collect()
    }

    /// Record that Swarm started replaying a state file via `/api/admin/state/file`.
    pub fn note_state_file(&self, workspace: &Path) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.workspace.is_none() {
            guard.workspace = Some(workspace.to_path_buf());
        }
        guard.restore.replaying = true;
        guard.not_applicable = false;
        Self::save_locked(&guard);
    }

    /// Hold `<workspace>/.glitch-ledger/replay.lock` exclusively and bump
    /// `replay.gen` once per replay while Swarm replays `kb/ledger/*`.
    pub fn hold_ledger_blocking(&self, workspace: &Path, wait: Duration) -> std::io::Result<()> {
        let mut hold = self.ledger_hold.lock().unwrap_or_else(|e| e.into_inner());
        hold.acquire(workspace, wait)
    }

    /// Update restore state from `/api/admin/configure`'s `state_restore` field
    /// (`"pending"`, `"complete"`, `"not_applicable"`, or absent) and release
    /// `replay.lock` once replay is no longer active.
    pub fn note_configure(
        &self,
        workspace: &Path,
        state_restore: Option<&str>,
        instance_id: Option<&str>,
    ) {
        let release = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if guard.workspace.is_none() {
                guard.workspace = Some(workspace.to_path_buf());
            }
            if let Some(id) = instance_id.filter(|s| !s.trim().is_empty()) {
                guard.instance_id = Some(id.to_owned());
            }
            guard.configured_since_start = true;
            match state_restore {
                Some("pending") => {
                    guard.restore.replaying = true;
                    guard.not_applicable = false;
                }
                Some("complete") => {
                    if guard.restore.replaying || guard.restore.restore_id.is_none() {
                        guard.restore.restore_id =
                            Some(fresh_restore_id(guard.restore.restore_id.as_deref()));
                    }
                    guard.restore.replaying = false;
                    guard.not_applicable = false;
                }
                Some("not_applicable") => {
                    if guard.restore.replaying {
                        tracing::warn!(
                            "cyber state-sync: ignoring state_restore=not_applicable while replay is in progress"
                        );
                    } else {
                        guard.not_applicable = true;
                    }
                }
                _ => {}
            }
            Self::save_locked(&guard);
            !guard.restore.replaying
        };
        if release {
            self.ledger_hold
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .release();
        }
    }

    pub fn ledger_held(&self) -> bool {
        self.ledger_hold
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .held()
    }

    /// Build the JSON payload consumed by `dyson_cyber_ledger::MirrorStatus::parse`.
    pub fn mirror_status_json(&self, prefix: &str) -> serde_json::Value {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let receipts: BTreeMap<String, Receipt> = guard
            .receipts
            .iter()
            .filter(|(path, _)| path.starts_with(prefix))
            .map(|(path, r)| (path.clone(), r.clone()))
            .collect();
        let mut diverged: Vec<String> = guard.diverged.values().cloned().collect();
        diverged.sort();
        diverged.dedup();
        let restore = if guard.restore.replaying {
            "pending"
        } else if guard.not_applicable {
            "not_applicable"
        } else if guard.restore.restore_id.is_some() {
            "complete"
        } else {
            "not_applicable"
        };
        serde_json::json!({
            "configured_since_start": guard.configured_since_start,
            "restore": restore,
            "restore_id": guard.restore.restore_id,
            "receipts": receipts,
            "diverged": diverged,
        })
    }
}

pub fn cyber_tracker() -> Arc<CyberSyncTracker> {
    CYBER_TRACKER
        .get_or_init(|| Arc::new(CyberSyncTracker::new()))
        .clone()
}

/// In-process `MirrorSource` wired into `LedgerService` in cyber mode.
pub fn cyber_mirror_source() -> dyson_cyber::ledger::MirrorSource {
    let tracker = cyber_tracker();
    Arc::new(move || Ok(tracker.mirror_status_json("kb/ledger/")))
}

pub fn note_cyber_state_file(workspace: &Path) {
    cyber_tracker().note_state_file(workspace);
}

pub async fn hold_cyber_ledger(workspace: &Path) -> std::io::Result<()> {
    let tracker = cyber_tracker();
    let ws = workspace.to_path_buf();
    tokio::task::spawn_blocking(move || tracker.hold_ledger_blocking(&ws, LEDGER_HOLD_WAIT))
        .await
        .map_err(std::io::Error::other)?
}

pub fn note_cyber_configure(
    workspace: &Path,
    state_restore: Option<&str>,
    instance_id: Option<&str>,
) {
    cyber_tracker().note_configure(workspace, state_restore, instance_id);
}

/// Trigger an immediate synchronous sync pass and wait for it to finish.
/// Used by `POST /api/admin/state/flush` before in-place rolling updates.
pub async fn flush() -> FlushResult {
    let tx = FLUSH_TX
        .get_or_init(|| Mutex::new(None))
        .lock()
        .ok()
        .and_then(|g| g.clone());
    let Some(tx) = tx else {
        let configured = config_snapshot().is_some();
        return FlushResult {
            configured,
            pushed: 0,
            failed: 0,
            diverged: cyber_tracker().diverged_paths(),
            oversize: Vec::new(),
            last_pass_at: 0,
            fully_mirrored: configured,
        };
    };
    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
    if tx.send(reply_tx).is_err() {
        let configured = config_snapshot().is_some();
        return FlushResult {
            configured,
            pushed: 0,
            failed: 1,
            diverged: cyber_tracker().diverged_paths(),
            oversize: Vec::new(),
            last_pass_at: 0,
            fully_mirrored: false,
        };
    }
    match tokio::time::timeout(Duration::from_secs(120), reply_rx).await {
        Ok(Ok(res)) => res,
        _ => FlushResult {
            configured: config_snapshot().is_some(),
            pushed: 0,
            failed: 1,
            diverged: cyber_tracker().diverged_paths(),
            oversize: Vec::new(),
            last_pass_at: 0,
            fully_mirrored: false,
        },
    }
}

#[derive(Clone, Debug, Default, Serialize, PartialEq, Eq)]
pub struct StateSyncStatus {
    pub configured: bool,
    pub last_success_at: Option<i64>,
    pub last_error_at: Option<i64>,
    pub last_error: Option<String>,
}

/// Reset the shared config to unconfigured; `/api/admin/configure` installs
/// the live URL and token.
fn install_unconfigured() -> Arc<Mutex<Option<StateSyncConfig>>> {
    let handle = config_handle();
    if let Ok(mut guard) = handle.lock() {
        *guard = None;
    }
    update_configured_status(false);
    handle
}

pub fn set_config(config: Option<StateSyncConfig>) {
    let configured = config.is_some();
    let handle = config_handle();
    if let Ok(mut guard) = handle.lock() {
        *guard = config;
    }
    update_configured_status(configured);
}

pub fn status_snapshot() -> StateSyncStatus {
    status_handle()
        .lock()
        .map(|guard| guard.clone())
        .unwrap_or_default()
}

pub fn config_snapshot() -> Option<StateSyncConfig> {
    config_handle().lock().ok().and_then(|guard| guard.clone())
}

/// Persist the active provider/model in Swarm before a managed Dyson reports
/// a model switch as successful. Local/non-Swarm Dysons have no state-sync
/// config and keep their existing file-only behavior.
pub async fn persist_model_selection(provider: &str, model: &str) -> Result<bool, String> {
    let Some(config) = config_snapshot() else {
        return Ok(false);
    };
    let url = model_selection_url(&config.url)
        .ok_or_else(|| "state-sync URL does not match the managed Dyson contract".to_owned())?;
    let response = crate::http::client()
        .post(url)
        .bearer_auth(&config.token)
        .json(&serde_json::json!({
            "provider": provider,
            "model": model,
        }))
        .send()
        .await
        .map_err(|e| format!("model selection request failed: {e}"))?;
    if response.status().is_success() {
        Ok(true)
    } else {
        Err(format!(
            "swarm rejected model selection: {}",
            response.status()
        ))
    }
}

fn model_selection_url(state_file_url: &str) -> Option<String> {
    state_file_url
        .trim_end_matches('/')
        .strip_suffix(STATE_FILE_PATH)
        .map(|base| format!("{base}{MODEL_SELECTION_PATH}"))
}

fn config_handle() -> Arc<Mutex<Option<StateSyncConfig>>> {
    CONFIG.get_or_init(|| Arc::new(Mutex::new(None))).clone()
}

fn status_handle() -> Arc<Mutex<StateSyncStatus>> {
    STATUS
        .get_or_init(|| Arc::new(Mutex::new(StateSyncStatus::default())))
        .clone()
}

fn update_configured_status(configured: bool) {
    let status = status_handle();
    if let Ok(mut guard) = status.lock() {
        guard.configured = configured;
        if !configured {
            guard.last_error = None;
            guard.last_error_at = None;
        }
    }
}

fn record_success() {
    let status = status_handle();
    if let Ok(mut guard) = status.lock() {
        guard.configured = true;
        guard.last_success_at = Some(now_secs());
        guard.last_error = None;
        guard.last_error_at = None;
    }
}

fn record_error(error: impl Into<String>) {
    let status = status_handle();
    if let Ok(mut guard) = status.lock() {
        guard.configured = true;
        guard.last_error_at = Some(now_secs());
        guard.last_error = Some(error.into());
    }
}

pub fn spawn_worker(workspace: PathBuf, chats: PathBuf) {
    spawn_worker_with_mode(workspace, chats, false, None);
}

pub fn spawn_worker_with_mode(
    workspace: PathBuf,
    chats: PathBuf,
    cyber: bool,
    instance_id: Option<String>,
) {
    let config = install_unconfigured();
    let tracker = cyber.then(|| {
        let t = cyber_tracker();
        t.bind_workspace(workspace.clone(), instance_id);
        t
    });
    let (flush_tx, mut flush_rx) = tokio::sync::mpsc::unbounded_channel::<FlushReply>();
    if let Ok(mut slot) = FLUSH_TX.get_or_init(|| Mutex::new(None)).lock() {
        *slot = Some(flush_tx);
    }
    let _handle = tokio::spawn(async move {
        let mut worker = StateSyncWorker::new_with_cyber(
            vec![
                SyncRoot {
                    namespace: "workspace",
                    path: workspace,
                },
                SyncRoot {
                    namespace: "chats",
                    path: chats,
                },
            ],
            tracker,
        );
        let mut last_config: Option<StateSyncConfig> = None;
        loop {
            let mut pending_flushes = Vec::new();
            tokio::select! {
                _ = tokio::time::sleep(SYNC_INTERVAL) => {}
                Some(reply) = flush_rx.recv() => {
                    pending_flushes.push(reply);
                    while let Ok(extra) = flush_rx.try_recv() {
                        pending_flushes.push(extra);
                    }
                }
            }
            let current = config.lock().ok().and_then(|guard| guard.clone());
            let result = if let Some(cfg) = current {
                if last_config.as_ref() != Some(&cfg) {
                    worker.clear_sent();
                    last_config = Some(cfg.clone());
                }
                worker.sync_once(&cfg).await
            } else {
                last_config = None;
                FlushResult {
                    configured: false,
                    pushed: 0,
                    failed: 0,
                    diverged: worker
                        .cyber
                        .as_ref()
                        .map(|t| t.diverged_paths())
                        .unwrap_or_default(),
                    oversize: Vec::new(),
                    last_pass_at: 0,
                    fully_mirrored: false,
                }
            };
            for reply in pending_flushes {
                let _ = reply.send(result.clone());
            }
        }
    });
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    len: u64,
    modified_ns: u128,
}

/// Files the pass skips for size, as `<namespace>/<path>`, sorted.
fn oversize_paths(files: &[FileSnapshot], max_bytes: u64) -> Vec<String> {
    let mut out: Vec<String> = files
        .iter()
        .filter(|file| file.stamp.len > max_bytes)
        .map(|file| format!("{}/{}", file.namespace, file.rel_path))
        .collect();
    out.sort();
    out
}

fn now_epoch_secs() -> i64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

#[derive(Debug, Clone)]
struct FileSnapshot {
    key: String,
    namespace: &'static str,
    rel_path: String,
    abs_path: PathBuf,
    stamp: FileStamp,
    mime: Option<&'static str>,
}

/// Per-file retry bookkeeping so a failing push can't spin at the sync
/// interval forever.
///
/// - Deterministic 4xx rejections park the file until its stamp (len +
///   mtime) actually changes — re-POSTing identical bytes would produce
///   the identical rejection.
/// - Transient failures (5xx, transport) back off exponentially per file,
///   capped at [`MAX_TRANSIENT_BACKOFF`].
#[derive(Debug, Clone)]
struct RetryState {
    /// Stamp the swarm deterministically rejected — skip until it changes.
    rejected_stamp: Option<FileStamp>,
    /// Consecutive transient failures.
    failures: u32,
    /// Earliest instant of the next transient retry attempt.
    next_attempt: std::time::Instant,
}

/// Classification of one push attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PushOutcome {
    Accepted,
    /// HTTP 409 Conflict in cyber mode: Swarm refused a diverged ledger
    /// segment or file. Acknowledge current stamp so we do not retry hot,
    /// record in `diverged`, and leave any prior accepted receipt intact.
    Diverged,
    /// Deterministic client-side rejection (4xx other than 408/429):
    /// retrying the same bytes cannot succeed.
    Rejected,
    /// Transient failure (5xx, 408/429, transport error): retry with backoff.
    Transient,
}

struct StateSyncWorker {
    roots: Vec<SyncRoot>,
    sent: BTreeMap<String, FileStamp>,
    retry: BTreeMap<String, RetryState>,
    /// Present only in cyber mode; `None` keeps ordinary Dyson sync unchanged.
    cyber: Option<Arc<CyberSyncTracker>>,
    /// Per-session mtime watermark for Strix/Mantis native history projections.
    native_seen: HashMap<PathBuf, SystemTime>,
}

impl StateSyncWorker {
    #[cfg_attr(not(test), allow(dead_code))]
    fn new(roots: Vec<SyncRoot>) -> Self {
        Self::new_with_cyber(roots, None)
    }

    fn new_with_cyber(roots: Vec<SyncRoot>, cyber: Option<Arc<CyberSyncTracker>>) -> Self {
        Self {
            roots,
            sent: BTreeMap::new(),
            retry: BTreeMap::new(),
            cyber,
            native_seen: HashMap::new(),
        }
    }

    fn max_file_bytes(&self) -> u64 {
        if self.cyber.is_some() {
            CYBER_MAX_SYNC_FILE_BYTES
        } else {
            MAX_SYNC_FILE_BYTES
        }
    }

    fn clear_sent(&mut self) {
        self.sent.clear();
        self.retry.clear();
        self.native_seen.clear();
    }

    /// Record a push outcome for `key`, returning `true` when accepted.
    fn note_outcome(&mut self, key: &str, stamp: FileStamp, outcome: PushOutcome) -> bool {
        match outcome {
            PushOutcome::Accepted | PushOutcome::Diverged => {
                self.retry.remove(key);
                true
            }
            PushOutcome::Rejected => {
                self.retry.insert(
                    key.to_owned(),
                    RetryState {
                        rejected_stamp: Some(stamp),
                        failures: 0,
                        next_attempt: std::time::Instant::now(),
                    },
                );
                false
            }
            PushOutcome::Transient => {
                let failures = self
                    .retry
                    .get(key)
                    .map_or(0, |s| s.failures)
                    .saturating_add(1);
                self.retry.insert(
                    key.to_owned(),
                    RetryState {
                        rejected_stamp: None,
                        failures,
                        next_attempt: std::time::Instant::now() + transient_backoff(failures),
                    },
                );
                false
            }
        }
    }

    /// Whether `key` at `stamp` is currently eligible for a push attempt.
    fn eligible(&self, key: &str, stamp: Option<FileStamp>) -> bool {
        match self.retry.get(key) {
            None => true,
            Some(state) => {
                if let (Some(rejected), Some(stamp)) = (state.rejected_stamp, stamp) {
                    // Parked on a deterministic rejection: only a content
                    // change makes a retry worthwhile.
                    return rejected != stamp;
                }
                if state.rejected_stamp.is_some() {
                    // Rejected tombstone-shaped entry with no new stamp.
                    return false;
                }
                std::time::Instant::now() >= state.next_attempt
            }
        }
    }

    async fn sync_changed_files(
        &mut self,
        config: &StateSyncConfig,
        files: Vec<FileSnapshot>,
        max_bytes: u64,
        is_cyber: bool,
    ) -> (u64, u64) {
        let mut pushed = 0u64;
        let mut failed = 0u64;
        for file in files {
            if self.sent.get(&file.key) == Some(&file.stamp) {
                self.retry.remove(&file.key);
                continue;
            }
            if file.stamp.len > max_bytes || !self.eligible(&file.key, Some(file.stamp)) {
                continue;
            }
            let Ok(bytes) = tokio::fs::read(&file.abs_path).await else {
                continue;
            };
            if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > max_bytes {
                continue;
            }
            let outcome = post_state_file(config, &file, Some(&bytes), false, is_cyber).await;
            match outcome {
                PushOutcome::Accepted => {
                    pushed += 1;
                    if let Some(tracker) = &self.cyber {
                        tracker.record_accepted(
                            file.namespace,
                            &file.key,
                            &file.rel_path,
                            Some(&bytes),
                        );
                    }
                }
                PushOutcome::Diverged => {
                    if let Some(tracker) = &self.cyber {
                        tracker.record_diverged(file.namespace, &file.key, &file.rel_path);
                    }
                }
                PushOutcome::Rejected | PushOutcome::Transient => {
                    failed += 1;
                }
            }
            if self.note_outcome(&file.key, file.stamp, outcome) {
                self.sent.insert(file.key, file.stamp);
            }
        }
        (pushed, failed)
    }

    async fn sync_deleted_files(
        &mut self,
        config: &StateSyncConfig,
        current_keys: &BTreeSet<String>,
        is_cyber: bool,
    ) -> (u64, u64) {
        let mut pushed = 0u64;
        let mut failed = 0u64;
        let stale: Vec<String> = self
            .sent
            .keys()
            .filter(|key| !current_keys.contains(*key))
            .cloned()
            .collect();
        for key in stale {
            let Some((namespace, rel_path)) = key.split_once(':') else {
                self.sent.remove(&key);
                continue;
            };
            if !self.eligible(&key, None) {
                continue;
            }
            let tombstone = FileSnapshot {
                key: key.clone(),
                namespace: if namespace == "workspace" {
                    "workspace"
                } else {
                    "chats"
                },
                rel_path: rel_path.to_owned(),
                abs_path: PathBuf::new(),
                stamp: FileStamp {
                    len: 0,
                    modified_ns: now_ns(),
                },
                mime: None,
            };
            match post_state_file(config, &tombstone, None, true, is_cyber).await {
                PushOutcome::Accepted => {
                    pushed += 1;
                    if let Some(tracker) = &self.cyber {
                        tracker.record_accepted(
                            tombstone.namespace,
                            &key,
                            &tombstone.rel_path,
                            None,
                        );
                    }
                    self.sent.remove(&key);
                    self.retry.remove(&key);
                }
                PushOutcome::Diverged => {
                    if let Some(tracker) = &self.cyber {
                        tracker.record_diverged(tombstone.namespace, &key, &tombstone.rel_path);
                    }
                    self.sent.remove(&key);
                    self.retry.remove(&key);
                }
                // Only content/path-shape rejections are permanent.
                // Auth, conflict, or server-policy 4xx responses can be
                // transient across resume/reconfigure, so keep tombstones
                // pending unless the swarm accepts them or says the remote
                // file is already absent.
                PushOutcome::Rejected => {
                    self.sent.remove(&key);
                    self.retry.remove(&key);
                }
                PushOutcome::Transient => {
                    failed += 1;
                    let _ = self.note_outcome(&key, tombstone.stamp, PushOutcome::Transient);
                }
            }
        }
        (pushed, failed)
    }

    async fn sync_once(&mut self, config: &StateSyncConfig) -> FlushResult {
        let is_cyber = self.cyber.is_some();
        let max_bytes = self.max_file_bytes();
        // The recursive directory walk is synchronous fs work — run it on
        // the blocking pool so a big tree doesn't stall the async runtime
        // every 5 seconds.
        let roots = self.roots.clone();
        let files = match tokio::task::spawn_blocking(move || collect_files(&roots)).await {
            Ok(files) => files,
            Err(e) => {
                tracing::warn!(error = %e, "state-sync: file walk task failed");
                return FlushResult {
                    configured: true,
                    pushed: 0,
                    failed: 1,
                    diverged: self
                        .cyber
                        .as_ref()
                        .map(|t| t.diverged_paths())
                        .unwrap_or_default(),
                    oversize: Vec::new(),
                    last_pass_at: 0,
                    fully_mirrored: false,
                };
            }
        };
        let current_keys: BTreeSet<String> = files.iter().map(|file| file.key.clone()).collect();
        let oversize = oversize_paths(&files, max_bytes);

        let (mut pushed, mut failed) = self
            .sync_changed_files(config, files, max_bytes, is_cyber)
            .await;
        let (deleted_pushed, deleted_failed) = self
            .sync_deleted_files(config, &current_keys, is_cyber)
            .await;
        pushed += deleted_pushed;
        failed += deleted_failed;

        // Cyber mode: project Strix and Mantis SQLite native histories into
        // the `chats` namespace using `dyson-native-history`.
        if let Some(tracker) = self.cyber.clone()
            && let Some(ws_root) = self
                .roots
                .iter()
                .find(|r| r.namespace == "workspace")
                .map(|r| r.path.clone())
        {
            let (native_pushed, native_failed) = self
                .sync_cyber_native_histories(config, &ws_root, &tracker)
                .await;
            pushed += native_pushed;
            failed += native_failed;
        }

        let diverged = self
            .cyber
            .as_ref()
            .map(|t| t.diverged_paths())
            .unwrap_or_default();
        let fully_mirrored = failed == 0 && oversize.is_empty();
        FlushResult {
            configured: true,
            pushed,
            failed,
            diverged,
            oversize,
            last_pass_at: now_epoch_secs(),
            fully_mirrored,
        }
    }

    async fn push_native_history_sessions(
        &mut self,
        config: &StateSyncConfig,
        tracker: &CyberSyncTracker,
        db: &Path,
        stamp: SystemTime,
        rel_prefix: &str,
        sessions: impl IntoIterator<Item = (String, Vec<u8>)>,
    ) -> (u64, u64) {
        let mut pushed = 0u64;
        let mut failed = 0u64;
        for (session, bytes) in sessions {
            if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > CYBER_MAX_SYNC_FILE_BYTES {
                continue;
            }
            let source_path = db.join(&session);
            if self
                .native_seen
                .get(&source_path)
                .is_some_and(|prior| *prior >= stamp)
            {
                continue;
            }
            let rel_path = format!("{rel_prefix}/{session}.jsonl");
            let key = format!("chats:{rel_path}");
            let snapshot = FileSnapshot {
                key: key.clone(),
                namespace: "chats",
                rel_path: rel_path.clone(),
                abs_path: source_path.clone(),
                stamp: FileStamp {
                    len: bytes.len() as u64,
                    modified_ns: stamp
                        .duration_since(UNIX_EPOCH)
                        .map(|d| d.as_nanos())
                        .unwrap_or(0),
                },
                mime: Some("application/x-ndjson"),
            };
            match post_state_file(config, &snapshot, Some(&bytes), false, true).await {
                PushOutcome::Accepted => {
                    pushed += 1;
                    tracker.record_accepted("chats", &key, &rel_path, Some(&bytes));
                    self.native_seen.insert(source_path, stamp);
                }
                PushOutcome::Diverged => {
                    tracker.record_diverged("chats", &key, &rel_path);
                    self.native_seen.insert(source_path, stamp);
                }
                PushOutcome::Rejected | PushOutcome::Transient => {
                    failed += 1;
                }
            }
        }
        (pushed, failed)
    }

    async fn sync_cyber_native_histories(
        &mut self,
        config: &StateSyncConfig,
        workspace: &Path,
        tracker: &CyberSyncTracker,
    ) -> (u64, u64) {
        let mut pushed = 0u64;
        let mut failed = 0u64;
        let ws = workspace.to_path_buf();
        let Ok((strix_dbs, mantis_dbs)) =
            tokio::task::spawn_blocking(move || discover_native_history_databases(&ws)).await
        else {
            return (0, 1);
        };

        for (db, run, stamp) in strix_dbs {
            match dyson_native_history::strix::read_projection(&db).await {
                Ok(sessions) => {
                    let (p, f) = self
                        .push_native_history_sessions(
                            config,
                            tracker,
                            &db,
                            stamp,
                            &format!("strix/{run}"),
                            sessions,
                        )
                        .await;
                    pushed += p;
                    failed += f;
                }
                Err(error) => {
                    failed += 1;
                    tracing::warn!(path = %db.display(), %error, "cyber state-sync: Strix native history projection failed");
                }
            }
        }

        for (db, run, source, stamp) in mantis_dbs {
            match dyson_native_history::mantis::read_projection(&db, &source).await {
                Ok(sessions) => {
                    let (p, f) = self
                        .push_native_history_sessions(
                            config,
                            tracker,
                            &db,
                            stamp,
                            &format!("mantis/{run}"),
                            sessions,
                        )
                        .await;
                    pushed += p;
                    failed += f;
                }
                Err(error) => {
                    failed += 1;
                    tracing::warn!(path = %db.display(), %error, "cyber state-sync: Mantis native history projection failed");
                }
            }
        }

        (pushed, failed)
    }
}

type StrixDbEntry = (PathBuf, String, SystemTime);
type MantisDbEntry = (PathBuf, String, String, SystemTime);

fn discover_native_history_databases(ws: &Path) -> (Vec<StrixDbEntry>, Vec<MantisDbEntry>) {
    let strix: Vec<_> = dyson_native_history::strix_databases(ws)
        .into_iter()
        .filter_map(|found| {
            let rel = found.dir.strip_prefix(ws).ok()?.to_str()?.replace('/', "_");
            Some((found.db, rel, found.stamp))
        })
        .collect();
    let mantis: Vec<_> = dyson_native_history::mantis_databases(ws)
        .into_iter()
        .filter_map(|found| {
            let rel = found.dir.strip_prefix(ws).ok()?.to_str()?.to_owned();
            let run_key = format!("run-{}", hex::encode(Sha256::digest(rel.as_bytes())));
            let source = found
                .db
                .strip_prefix(ws)
                .unwrap_or(&found.db)
                .to_string_lossy()
                .into_owned();
            Some((found.db, run_key, source, found.stamp))
        })
        .collect();
    (strix, mantis)
}

#[derive(Serialize)]
struct StateFileUpload<'a> {
    namespace: &'a str,
    path: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    mime: Option<&'a str>,
    updated_at: i64,
    deleted: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    body_b64: Option<String>,
}

fn classify_non_success_upload(
    file: &FileSnapshot,
    status: reqwest::StatusCode,
    deleted: bool,
    cyber: bool,
) -> PushOutcome {
    if cyber && status == reqwest::StatusCode::CONFLICT {
        tracing::warn!(
            namespace = %file.namespace,
            path = %file.rel_path,
            "cyber state-sync: swarm refused diverged file (409)"
        );
        return PushOutcome::Diverged;
    }
    let error = format!("swarm rejected file push: {status}");
    tracing::warn!(
        status = %status,
        namespace = %file.namespace,
        path = %file.rel_path,
        "state-sync: swarm rejected file push"
    );
    record_error(error);
    if deleted
        && matches!(
            status,
            reqwest::StatusCode::NOT_FOUND | reqwest::StatusCode::GONE
        )
    {
        PushOutcome::Accepted
    } else if is_permanent_state_file_rejection(status) {
        PushOutcome::Rejected
    } else {
        PushOutcome::Transient
    }
}

async fn post_state_file(
    config: &StateSyncConfig,
    file: &FileSnapshot,
    body: Option<&[u8]>,
    deleted: bool,
    cyber: bool,
) -> PushOutcome {
    let upload = StateFileUpload {
        namespace: file.namespace,
        path: &file.rel_path,
        mime: file.mime,
        updated_at: ns_to_secs(file.stamp.modified_ns),
        deleted,
        body_b64: body.map(|bytes| B64.encode(bytes)),
    };
    match crate::http::client()
        .post(&config.url)
        .bearer_auth(&config.token)
        .json(&upload)
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => {
            record_success();
            PushOutcome::Accepted
        }
        Ok(resp) => classify_non_success_upload(file, resp.status(), deleted, cyber),
        Err(e) => {
            let error = e.to_string();
            tracing::warn!(
                error = %e,
                namespace = %file.namespace,
                path = %file.rel_path,
                "state-sync: file push failed"
            );
            record_error(error);
            PushOutcome::Transient
        }
    }
}

fn is_permanent_state_file_rejection(status: reqwest::StatusCode) -> bool {
    matches!(
        status,
        reqwest::StatusCode::BAD_REQUEST
            | reqwest::StatusCode::PAYLOAD_TOO_LARGE
            | reqwest::StatusCode::UNSUPPORTED_MEDIA_TYPE
            | reqwest::StatusCode::UNPROCESSABLE_ENTITY
    )
}

fn collect_files(roots: &[SyncRoot]) -> Vec<FileSnapshot> {
    let mut out = Vec::new();
    for root in roots {
        collect_root(root, &root.path, &mut out);
    }
    out
}

/// Test-only probe recording which directories the walk actually enters,
/// so the prune behaviour is assertable (traversal has no other observable
/// side effect).
#[cfg(test)]
pub(crate) mod walk_probe {
    use std::cell::RefCell;
    use std::path::{Path, PathBuf};

    thread_local! {
        static VISITED: RefCell<Option<Vec<PathBuf>>> = const { RefCell::new(None) };
    }

    pub(crate) fn start() {
        VISITED.with(|v| *v.borrow_mut() = Some(Vec::new()));
    }

    pub(crate) fn record(dir: &Path) {
        VISITED.with(|v| {
            if let Some(list) = v.borrow_mut().as_mut() {
                list.push(dir.to_path_buf());
            }
        });
    }

    pub(crate) fn take() -> Vec<PathBuf> {
        VISITED.with(|v| v.borrow_mut().take().unwrap_or_default())
    }
}

fn collect_root(root: &SyncRoot, dir: &Path, out: &mut Vec<FileSnapshot>) {
    #[cfg(test)]
    walk_probe::record(dir);
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            // Prune non-syncable subtrees instead of walking them:
            // `should_sync` rejects any path with a hidden/unclean
            // component, so nothing under such a directory can ever
            // sync — and this walk runs every 5 seconds (a workspace
            // `.git` tree alone is tens of thousands of entries).
            let Ok(rel) = path.strip_prefix(&root.path) else {
                continue;
            };
            if should_descend(root.namespace, rel) {
                collect_root(root, &path, out);
            }
            continue;
        }
        if !file_type.is_file() {
            continue;
        }
        let Ok(rel) = path.strip_prefix(&root.path) else {
            continue;
        };
        if !should_sync(root.namespace, rel) {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let rel_path = slash_path(rel);
        if is_zero_byte_chat_transcript(root.namespace, &rel_path, meta.len()) {
            continue;
        }
        let key = format!("{}:{rel_path}", root.namespace);
        let mime = mime_for(rel);
        out.push(FileSnapshot {
            key,
            namespace: root.namespace,
            rel_path,
            abs_path: path,
            stamp: FileStamp {
                len: meta.len(),
                modified_ns: modified_ns(&meta),
            },
            mime,
        });
    }
}

/// Whether the walk should recurse into this directory.  The workspace
/// allowlist is path-shaped, so prune visible but unsyncable trees like
/// `target/` and `node_modules/` instead of re-walking them every poll.
fn should_descend(namespace: &str, rel: &Path) -> bool {
    if has_hidden_or_unclean_component(rel) {
        return false;
    }
    if namespace == "chats" {
        return true;
    }
    if namespace != "workspace" {
        return false;
    }
    let parts: Vec<&str> = rel
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => s.to_str(),
            _ => None,
        })
        .collect();
    matches!(
        parts.as_slice(),
        ["memory", ..]
            | ["kb", ..]
            | ["skills", ..]
            | ["channels"]
            | ["channels", _]
            | ["channels", _, "memory", ..]
    )
}

fn should_sync(namespace: &str, rel: &Path) -> bool {
    rel.to_str()
        .is_some_and(|path| is_durable_state_path(namespace, path))
}

pub(crate) fn is_durable_state_file_path(namespace: &str, rel_path: &str) -> bool {
    is_durable_state_path(namespace, rel_path)
}

pub(crate) fn is_zero_byte_chat_transcript(namespace: &str, rel_path: &str, len: u64) -> bool {
    len == 0 && dyson_common::state_sync::is_zero_byte_chat_transcript(namespace, rel_path, &[])
}

fn slash_path(path: &Path) -> String {
    path.components()
        .filter_map(|c| match c {
            Component::Normal(s) => s.to_str(),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn mime_for(path: &Path) -> Option<&'static str> {
    match path.extension().and_then(|s| s.to_str()) {
        Some("md") => Some("text/markdown"),
        Some("json") => Some("application/json"),
        Some("txt") => Some("text/plain"),
        Some("toml") => Some("application/toml"),
        Some("yaml" | "yml") => Some("application/yaml"),
        Some("jsonl") => Some("application/x-ndjson"),
        _ => None,
    }
}

fn modified_ns(meta: &std::fs::Metadata) -> u128 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or_else(now_ns)
}

fn now_ns() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

fn ns_to_secs(ns: u128) -> i64 {
    i64::try_from(ns / 1_000_000_000).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {

    #[test]
    fn oversize_paths_lists_only_files_over_the_cap_sorted() {
        let snap = |namespace: &'static str, rel: &str, len: u64| FileSnapshot {
            key: format!("{namespace}/{rel}"),
            namespace,
            rel_path: rel.to_owned(),
            abs_path: PathBuf::from(rel),
            stamp: FileStamp {
                len,
                modified_ns: 0,
            },
            mime: None,
        };
        let files = vec![
            snap("workspace", "z.md", 11),
            snap("chats", "a/b.jsonl", 10),
            snap("chats", "c.jsonl", 12),
        ];
        assert_eq!(
            oversize_paths(&files, 10),
            vec!["chats/c.jsonl".to_owned(), "workspace/z.md".to_owned()]
        );
        assert!(oversize_paths(&files, 12).is_empty());
    }

    use super::*;
    use serde_json::Value;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[test]
    fn set_config_initializes_global_handle() {
        let cfg = StateSyncConfig {
            url: format!(
                "https://swarm.test{}",
                dyson_common::contracts::SWARM_INTERNAL_STATE_FILE_PATH
            ),
            token: "st_test".into(),
        };

        set_config(Some(cfg.clone()));
        let current = CONFIG
            .get()
            .and_then(|handle| handle.lock().ok().and_then(|guard| guard.clone()));

        assert_eq!(current, Some(cfg));
        assert!(status_snapshot().configured);
    }

    #[test]
    fn model_selection_uses_sibling_internal_endpoint() {
        assert_eq!(
            model_selection_url("https://swarm.test/v1/internal/state/file").as_deref(),
            Some("https://swarm.test/v1/internal/model-selection")
        );
        assert!(model_selection_url("https://swarm.test/not-state").is_none());
    }

    #[test]
    fn workspace_allowlist_is_narrow() {
        assert!(should_sync("workspace", Path::new("MEMORY.md")));
        assert!(should_sync("workspace", Path::new("NOTES.MD")));
        assert!(should_sync("workspace", Path::new("kb/facts.json")));
        assert!(should_sync("workspace", Path::new("skills/a/SKILL.md")));
        assert!(should_sync("workspace", Path::new("skills/a/icon.svg")));
        assert!(should_sync(
            "workspace",
            Path::new("channels/group-1/MEMORY.md")
        ));
        assert!(should_sync(
            "workspace",
            Path::new("channels/group-1/memory/2026-05-09.md")
        ));
        assert!(should_sync(
            "workspace",
            Path::new("channels/group-1/_audit.jsonl")
        ));
        assert!(!should_sync("workspace", Path::new(".env")));
        assert!(!should_sync("workspace", Path::new("dyson.json")));
        assert!(!should_sync("workspace", Path::new("memory.db")));
        assert!(!should_sync(
            "workspace",
            Path::new("channels/group-1/memory.db")
        ));
        assert!(!should_sync(
            "workspace",
            Path::new("channels/group-1/.workspace_version")
        ));
        assert!(!should_sync("workspace", Path::new("../MEMORY.md")));
    }

    #[test]
    fn chats_allowlist_keeps_clean_chat_tree() {
        assert!(should_sync("chats", Path::new("c-1/transcript.json")));
        assert!(should_sync(
            "chats",
            Path::new("c-1/archives/2026-05-02T10-00-00.json")
        ));
        assert!(should_sync("chats", Path::new("c-1/media/f1.b64")));
        assert!(should_sync("chats", Path::new("c-1/artefacts/a1.body")));
        assert!(should_sync("chats", Path::new("c-1/files/f1.bin")));
        assert!(should_sync("chats", Path::new("c-1/feedback.json")));
        assert!(!should_sync("chats", Path::new(".chats_version")));
        assert!(!should_sync("chats", Path::new("c-1/.tmp")));
        assert!(!should_sync("chats", Path::new("../c-1/transcript.json")));
    }

    #[test]
    fn state_push_permanent_rejections_are_narrow() {
        assert!(is_permanent_state_file_rejection(
            reqwest::StatusCode::BAD_REQUEST
        ));
        assert!(is_permanent_state_file_rejection(
            reqwest::StatusCode::PAYLOAD_TOO_LARGE
        ));
        assert!(!is_permanent_state_file_rejection(
            reqwest::StatusCode::UNAUTHORIZED
        ));
        assert!(!is_permanent_state_file_rejection(
            reqwest::StatusCode::FORBIDDEN
        ));
        assert!(!is_permanent_state_file_rejection(
            reqwest::StatusCode::CONFLICT
        ));
    }

    #[tokio::test]
    async fn sync_once_posts_changed_workspace_file() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/state"))
            .and(header("authorization", "Bearer st_test"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("MEMORY.md"), "hello").unwrap();
        std::fs::write(dir.path().join(".env"), "secret").unwrap();

        let cfg = StateSyncConfig {
            url: format!("{}/state", server.uri()),
            token: "st_test".into(),
        };
        let mut worker = StateSyncWorker::new(vec![SyncRoot {
            namespace: "workspace",
            path: dir.path().to_path_buf(),
        }]);
        worker.sync_once(&cfg).await;
        worker.sync_once(&cfg).await;

        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
        assert_eq!(body["namespace"], "workspace");
        assert_eq!(body["path"], "MEMORY.md");
        assert_eq!(body["mime"], "text/markdown");
        assert_eq!(
            B64.decode(body["body_b64"].as_str().unwrap()).unwrap(),
            b"hello"
        );
    }

    #[tokio::test]
    async fn sync_once_skips_zero_byte_chat_transcripts() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/state"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let chat = dir.path().join("c-1");
        std::fs::create_dir_all(&chat).unwrap();
        std::fs::write(chat.join("transcript.json"), b"").unwrap();
        std::fs::write(chat.join("activity.jsonl"), b"{\"ok\":true}\n").unwrap();

        let cfg = StateSyncConfig {
            url: format!("{}/state", server.uri()),
            token: "st_test".into(),
        };
        let mut worker = StateSyncWorker::new(vec![SyncRoot {
            namespace: "chats",
            path: dir.path().to_path_buf(),
        }]);
        worker.sync_once(&cfg).await;

        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
        assert_eq!(body["namespace"], "chats");
        assert_eq!(body["path"], "c-1/activity.jsonl");
    }

    // Regression: a deterministic 4xx rejection (e.g. 413 payload too
    // large) used to be retried every 5s forever — full re-read +
    // re-base64 + re-POST at 0.2 Hz per file.  A 4xx must park the file
    // until its content actually changes.
    #[tokio::test]
    async fn rejected_4xx_file_is_not_retried_until_it_changes() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/state"))
            .respond_with(ResponseTemplate::new(413))
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("MEMORY.md");
        std::fs::write(&file, "hello").unwrap();

        let cfg = StateSyncConfig {
            url: format!("{}/state", server.uri()),
            token: "st_test".into(),
        };
        let mut worker = StateSyncWorker::new(vec![SyncRoot {
            namespace: "workspace",
            path: dir.path().to_path_buf(),
        }]);
        worker.sync_once(&cfg).await;
        worker.sync_once(&cfg).await;
        worker.sync_once(&cfg).await;
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            1,
            "a permanently-rejected file must not be re-POSTed while unchanged"
        );

        // Once the file changes (different stamp), it becomes eligible again.
        std::fs::write(&file, "hello, but smaller now?").unwrap();
        worker.sync_once(&cfg).await;
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            2,
            "a changed file must be retried after a previous rejection"
        );
    }

    // Transient failures (5xx / network) must back off per file instead
    // of re-POSTing every 5s cycle.
    #[tokio::test]
    async fn transient_5xx_backs_off_between_cycles() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/state"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("MEMORY.md"), "hello").unwrap();

        let cfg = StateSyncConfig {
            url: format!("{}/state", server.uri()),
            token: "st_test".into(),
        };
        let mut worker = StateSyncWorker::new(vec![SyncRoot {
            namespace: "workspace",
            path: dir.path().to_path_buf(),
        }]);
        worker.sync_once(&cfg).await;
        // Immediately-following cycles are inside the backoff window.
        worker.sync_once(&cfg).await;
        worker.sync_once(&cfg).await;
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            1,
            "back-to-back cycles must not re-POST a transiently-failing file"
        );
        // (record_error still fires on the failed push, but STATUS is a
        // process-wide global shared with concurrently-running tests, so
        // asserting on the snapshot here would be racy.)
    }

    // Regression: the 5s walk used to recurse into every subdirectory —
    // including hidden ones like `.git`, whose contents can never sync
    // (should_sync rejects any hidden path component).  A workspace .git
    // tree alone is tens of thousands of entries scanned at 0.2 Hz.
    #[test]
    fn walk_never_descends_into_hidden_directories() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("MEMORY.md"), "hello").unwrap();
        let hidden = dir.path().join(".git").join("objects").join("aa");
        std::fs::create_dir_all(&hidden).unwrap();
        std::fs::write(hidden.join("blob"), "junk").unwrap();
        let visible = dir.path().join("kb");
        std::fs::create_dir_all(&visible).unwrap();
        std::fs::write(visible.join("facts.md"), "fact").unwrap();
        let node_modules = dir.path().join("node_modules").join("pkg");
        std::fs::create_dir_all(&node_modules).unwrap();
        std::fs::write(node_modules.join("README.md"), "junk").unwrap();
        let target = dir.path().join("target").join("debug");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("README.md"), "junk").unwrap();

        walk_probe::start();
        let files = collect_files(&[SyncRoot {
            namespace: "workspace",
            path: dir.path().to_path_buf(),
        }]);
        let visited = walk_probe::take();

        // Output unchanged: only syncable files collected.
        let keys: BTreeSet<String> = files.into_iter().map(|f| f.key).collect();
        assert!(keys.contains("workspace:MEMORY.md"));
        assert!(keys.contains("workspace:kb/facts.md"));
        assert_eq!(keys.len(), 2);

        // But the walk itself must have pruned hidden and visible
        // non-syncable subtrees.
        // (Compare paths relative to the walk root — the tempdir itself
        // has a hidden `.tmpXXXX` name.)
        let pruned_visits: Vec<_> = visited
            .iter()
            .filter_map(|p| p.strip_prefix(dir.path()).ok())
            .filter(|rel| {
                rel.components().any(|c| {
                    matches!(c, Component::Normal(s)
                        if s.to_str().is_some_and(|s| s.starts_with('.')))
                        || matches!(c, Component::Normal(s)
                            if matches!(s.to_str(), Some("node_modules" | "target")))
                })
            })
            .collect();
        assert!(
            pruned_visits.is_empty(),
            "the walk must not descend into pruned directories: {pruned_visits:?}"
        );
        assert!(
            visited.iter().any(|p| p.ends_with("kb")),
            "syncable subdirectories must still be walked: {visited:?}"
        );
    }

    #[test]
    fn transient_backoff_schedule_grows_and_caps() {
        // First failure waits at least one full sync interval, doubling
        // after that, capped so a file can never be parked forever.
        let mut prev = Duration::ZERO;
        for failures in 1..=16u32 {
            let d = transient_backoff(failures);
            assert!(
                d >= SYNC_INTERVAL,
                "backoff must be at least one sync interval, got {d:?}"
            );
            assert!(d >= prev, "backoff must be monotonic");
            assert!(
                d <= MAX_TRANSIENT_BACKOFF,
                "backoff must cap at {MAX_TRANSIENT_BACKOFF:?}, got {d:?}"
            );
            prev = d;
        }
        assert_eq!(transient_backoff(1), SYNC_INTERVAL * 2);
        assert_eq!(transient_backoff(2), SYNC_INTERVAL * 4);
        assert_eq!(transient_backoff(30), MAX_TRANSIENT_BACKOFF);
    }

    #[tokio::test]
    async fn sync_once_posts_tombstone_after_delete() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/state"))
            .respond_with(ResponseTemplate::new(204))
            .expect(2)
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("MEMORY.md");
        std::fs::write(&path, "hello").unwrap();

        let cfg = StateSyncConfig {
            url: format!("{}/state", server.uri()),
            token: "st_test".into(),
        };
        let mut worker = StateSyncWorker::new(vec![SyncRoot {
            namespace: "workspace",
            path: dir.path().to_path_buf(),
        }]);
        worker.sync_once(&cfg).await;
        std::fs::remove_file(path).unwrap();
        worker.sync_once(&cfg).await;

        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 2);
        let tombstone: Value = serde_json::from_slice(&requests[1].body).unwrap();
        assert_eq!(tombstone["path"], "MEMORY.md");
        assert_eq!(tombstone["deleted"], true);
        assert!(tombstone.get("body_b64").is_none());
    }

    #[tokio::test]
    async fn cyber_sync_tracks_receipts_and_records_409_as_diverged() {
        let server = MockServer::start().await;
        // First push succeeds with 204; second push (modified file) gets 409 Conflict.
        Mock::given(method("POST"))
            .and(path("/state"))
            .respond_with(ResponseTemplate::new(204))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/state"))
            .respond_with(ResponseTemplate::new(409))
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let seg_dir = dir.path().join("kb/ledger/inv1/segments");
        std::fs::create_dir_all(&seg_dir).unwrap();
        let seg = seg_dir.join("0001.jsonl");
        std::fs::write(&seg, "{\"seq\":1}\n").unwrap();

        let tracker = Arc::new(CyberSyncTracker::new());
        tracker.bind_workspace(dir.path().to_path_buf(), Some("inst-1".into()));
        let cfg = StateSyncConfig {
            url: format!("{}/state", server.uri()),
            token: "st_test".into(),
        };
        let mut worker = StateSyncWorker::new_with_cyber(
            vec![SyncRoot {
                namespace: "workspace",
                path: dir.path().to_path_buf(),
            }],
            Some(Arc::clone(&tracker)),
        );

        let first = worker.sync_once(&cfg).await;
        assert_eq!(first.pushed, 1);
        assert_eq!(first.failed, 0);
        assert!(first.diverged.is_empty());

        let status1 = tracker.mirror_status_json("kb/ledger/");
        let rel = "kb/ledger/inv1/segments/0001.jsonl";
        let orig_sha = status1["receipts"][rel]["sha256"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(orig_sha.len(), 64);
        assert!(dir.path().join(CYBER_SEEN_FILE).exists());

        // Modify the segment and trigger a 409 conflict from Swarm.
        std::fs::write(&seg, "{\"seq\":1,\"mutated\":true}\n").unwrap();
        let second = worker.sync_once(&cfg).await;
        let expected_diverged = format!("workspace/{rel}");
        assert_eq!(
            second.failed, 0,
            "409 must be recorded as diverged, not generic failure"
        );
        assert_eq!(second.diverged, vec![expected_diverged.clone()]);

        let status2 = tracker.mirror_status_json("kb/ledger/");
        assert_eq!(
            status2["receipts"][rel]["sha256"].as_str(),
            Some(orig_sha.as_str()),
            "409 must not overwrite the previously accepted receipt"
        );
        assert_eq!(status2["diverged"], serde_json::json!([expected_diverged]));

        // Verify MirrorStatus::parse round-trips receipts & diverged cleanly.
        let parsed = dyson_cyber_ledger::MirrorStatus::parse(&status2);
        assert_eq!(
            parsed
                .receipts
                .get("inv1/segments/0001.jsonl")
                .map(|r| r.sha256.as_str()),
            Some(orig_sha.as_str())
        );
        assert_eq!(parsed.diverged, vec!["inv1/segments/0001.jsonl".to_owned()]);

        // Subsequent tick without changes does not hot-loop the diverged file.
        let count_before = server.received_requests().await.unwrap().len();
        let third = worker.sync_once(&cfg).await;
        assert_eq!(third.failed, 0);
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            count_before
        );
    }

    #[test]
    fn cyber_sync_holds_ledger_lock_and_bumps_generation_until_configure_complete() {
        let dir = tempfile::tempdir().unwrap();
        let tracker = CyberSyncTracker::new();
        tracker.bind_workspace(dir.path().to_path_buf(), Some("inst-1".into()));

        tracker
            .hold_ledger_blocking(dir.path(), LEDGER_HOLD_WAIT)
            .unwrap();
        tracker.note_state_file(dir.path());
        let status = tracker.mirror_status_json("kb/ledger/");
        assert_eq!(status["restore"], "pending");
        assert!(tracker.ledger_held());

        let gen_path = dir.path().join(".glitch-ledger/replay.gen");
        assert!(
            gen_path.exists(),
            "replay.gen must be written during replay"
        );
        let lock_file = std::fs::File::open(dir.path().join(".glitch-ledger/replay.lock")).unwrap();
        assert!(
            lock_file.try_lock().is_err(),
            "replay.lock must stay held until configure reports complete"
        );

        tracker.note_configure(dir.path(), Some("complete"), Some("inst-1"));
        assert!(!tracker.ledger_held());
        let status_done = tracker.mirror_status_json("kb/ledger/");
        assert_eq!(status_done["restore"], "complete");
        assert_eq!(status_done["configured_since_start"], true);
        let parsed = dyson_cyber_ledger::MirrorStatus::parse(&status_done);
        assert!(matches!(
            parsed.restore_signal(),
            dyson_cyber_ledger::RestoreSignal::Complete { .. }
        ));
        assert!(
            lock_file.try_lock().is_ok(),
            "replay.lock must be released once configure reports complete"
        );
        let _ = lock_file.unlock();
    }

    #[tokio::test]
    async fn cyber_sync_projects_strix_and_mantis_native_histories_only_in_cyber_mode() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/state"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let strix_run_id = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let strix_state = dir
            .path()
            .join(format!("kb/testing/{strix_run_id}/strix_runs/run_1/.state"));
        std::fs::create_dir_all(&strix_state).unwrap();
        let strix_db = rusqlite::Connection::open(strix_state.join("agents.db")).unwrap();
        strix_db
            .execute_batch(
                "CREATE TABLE agent_messages (id INTEGER PRIMARY KEY, session_id TEXT, message_data TEXT, created_at TEXT);
                 INSERT INTO agent_messages (session_id, message_data, created_at)
                 VALUES ('root_agent', '{\"role\":\"assistant\",\"content\":\"Found XSS\"}', '2026-01-01 00:00:00');",
            )
            .unwrap();
        drop(strix_db);

        let mantis_run_id = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let mantis_state = dir
            .path()
            .join(format!("kb/testing/{mantis_run_id}/.state"));
        std::fs::create_dir_all(&mantis_state).unwrap();
        let mantis_db = rusqlite::Connection::open(mantis_state.join("sessions.db")).unwrap();
        mantis_db
            .execute_batch(
                "CREATE TABLE events (id TEXT, app_name TEXT, user_id TEXT, session_id TEXT, timestamp REAL, event_data TEXT);
                 INSERT INTO events (id, app_name, user_id, session_id, timestamp, event_data)
                 VALUES ('ev1', 'mantis', 'u1', 's1', 1700000000.0, '{\"author\":\"model\",\"content\":{\"parts\":[{\"text\":\"Reviewed repo\"}]}}');",
            )
            .unwrap();
        drop(mantis_db);

        let cfg = StateSyncConfig {
            url: format!("{}/state", server.uri()),
            token: "st_test".into(),
        };

        // Ordinary mode: does NOT project chats/strix/... or chats/mantis/...
        let mut ordinary = StateSyncWorker::new(vec![SyncRoot {
            namespace: "workspace",
            path: dir.path().to_path_buf(),
        }]);
        ordinary.sync_once(&cfg).await;
        let ordinary_reqs = server.received_requests().await.unwrap();
        let ordinary_chat_pushes: Vec<Value> = ordinary_reqs
            .iter()
            .filter_map(|r| serde_json::from_slice::<Value>(&r.body).ok())
            .filter(|v| v["namespace"] == "chats")
            .collect();
        assert!(
            ordinary_chat_pushes.is_empty(),
            "ordinary Dyson must not project Strix/Mantis native histories"
        );

        // Cyber mode: projects BOTH Strix and Mantis native histories to namespace "chats".
        let tracker = Arc::new(CyberSyncTracker::new());
        tracker.bind_workspace(dir.path().to_path_buf(), Some("inst-1".into()));
        let mut cyber_worker = StateSyncWorker::new_with_cyber(
            vec![SyncRoot {
                namespace: "workspace",
                path: dir.path().to_path_buf(),
            }],
            Some(tracker),
        );
        cyber_worker.sync_once(&cfg).await;
        let all_reqs = server.received_requests().await.unwrap();
        let strix_projected: Vec<Value> = all_reqs
            .iter()
            .filter_map(|r| serde_json::from_slice::<Value>(&r.body).ok())
            .filter(|v| {
                v["namespace"] == "chats"
                    && v["path"].as_str().is_some_and(|p| p.starts_with("strix/"))
            })
            .collect();
        let mantis_projected: Vec<Value> = all_reqs
            .iter()
            .filter_map(|r| serde_json::from_slice::<Value>(&r.body).ok())
            .filter(|v| {
                v["namespace"] == "chats"
                    && v["path"].as_str().is_some_and(|p| p.starts_with("mantis/"))
            })
            .collect();
        assert!(
            !strix_projected.is_empty(),
            "cyber mode must project Strix native history under chats/strix/"
        );
        assert!(
            !mantis_projected.is_empty(),
            "cyber mode must project Mantis native history under chats/mantis/"
        );
    }

    #[test]
    fn cyber_sync_raises_file_cap_while_ordinary_stays_at_5mib() {
        let dir = tempfile::tempdir().unwrap();
        let ordinary = StateSyncWorker::new(vec![SyncRoot {
            namespace: "workspace",
            path: dir.path().to_path_buf(),
        }]);
        assert_eq!(ordinary.max_file_bytes(), 5 * 1024 * 1024);

        let tracker = Arc::new(CyberSyncTracker::new());
        let cyber = StateSyncWorker::new_with_cyber(
            vec![SyncRoot {
                namespace: "workspace",
                path: dir.path().to_path_buf(),
            }],
            Some(tracker),
        );
        assert_eq!(cyber.max_file_bytes(), 16 * 1024 * 1024);
    }
}

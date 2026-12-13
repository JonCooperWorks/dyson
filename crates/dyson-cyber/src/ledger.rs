//! Dyson Cyber's investigation ledger service (`dyson-cyber-ledger` has no
//! HTTP and no run-manager types).
//!
//! [`LedgerService::start`] opens the ledger read-only under
//! `<workspace>/kb/ledger` (hidden state in `<workspace>/.glitch-ledger`),
//! tries the start gate as a same-boot restart, and starts:
//!
//! - the Unix socket `/run/glitch/ledger.sock` for the Strix bridge
//!   (`glitch-ledger-mcp`), answering only the tool set for a run's
//!   capability;
//! - the mirror status poller reading in-process from Dyson's
//!   `swarm_state_sync` status feed (replacing Glitch's sidecar HTTP poll),
//!   which opens the gate on a restore signal, records refused uploads and
//!   purges deletions;
//! - the periodic importer for active runs' native histories and any legacy
//!   session directories, never on a request path.
//!
//! Run capabilities are minted in `Runs::start_as` through [`RunLedger`]
//! and revoked in `Runs::finish`, which hands the ended run back here for
//! its run-end import.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use dyson_cyber_ledger::{
    AttachedRole, AttachmentView, Caller, Capabilities, Config, EventKind, Gate, ImportLimits,
    ImportTarget, Importer, Ledger, LedgerError, Limits, MirrorStatus, Principal, ReportChunk,
    ReportReader, RestoreSignal, RunDecision, RunFact, RunFacts, RunInfo, RunRequestFields,
    RunRequestValidator, RunRequestView, RunState, SessionFact, SocketOptions, ToolSet,
    ValidatedRunRequest, Viewer, bind_socket, poll_mirror, serve_socket, tool_names, tool_schemas,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::runs::{Owner, Run, RunError, RunLedger, RunStatus, Runs, valid_id};
use crate::tools::requested::{self, Proposal};

/// The longest native tool-call text served.
pub const NATIVE_MAX: usize = 64 * 1024;
/// How long the gate may wait for a restore signal before the operator
/// may override it.
pub const OVERRIDE_AFTER: Duration = Duration::from_secs(600);
/// Read sets a run may be granted beyond its home.
pub const MAX_READ: usize = 15;

/// In-process mirror status producer wired from Dyson's `swarm_state_sync`.
/// Returns a JSON payload matching `MirrorStatus::parse`.
pub type MirrorSource = Arc<dyn Fn() -> Result<Value, String> + Send + Sync>;

/// Optional callback resolving Dyson conversation bindings into ledger
/// `SessionFact` records.
pub type SessionLookup = Arc<dyn Fn(&str) -> Option<SessionFact> + Send + Sync>;

/// Where the ledger lives and how it receives mirror status.
pub struct Settings {
    /// `<workspace>/kb/ledger`.
    pub root: PathBuf,
    /// `<workspace>/.glitch-ledger`.
    pub state_dir: PathBuf,
    /// Swarm instance ID (`SWARM_INSTANCE_ID`).
    pub instance_id: Option<String>,
    /// `/proc/sys/kernel/random/boot_id`.
    pub boot_id_file: PathBuf,
    /// `/run/glitch/ledger.sock`; `None` serves no socket.
    pub socket: Option<PathBuf>,
    /// `/run/glitch/cap`.
    pub cap_dir: PathBuf,
    /// In-process mirror status source (from `swarm_state_sync`).
    pub mirror_source: Option<MirrorSource>,
    /// Optional lookup for Dyson conversation-to-investigation bindings.
    pub session_lookup: Option<SessionLookup>,
    pub override_after: Duration,
    pub import_every: Duration,
    pub mirror_every: Duration,
}

struct Ready {
    ledger: Arc<Ledger>,
    tools: Arc<ToolSet>,
    capabilities: Arc<Capabilities>,
    importer: Arc<Importer>,
    cap_dir: PathBuf,
    mirror_seen: Arc<AtomicBool>,
    mirror_source: Option<MirrorSource>,
    pending: Pending,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
#[serde(tag = "job", content = "run_id", rename_all = "snake_case")]
pub(crate) enum Job {
    RunEnd(String),
    Link(String),
}

struct Pending {
    path: PathBuf,
    jobs: Mutex<BTreeSet<Job>>,
}

impl Pending {
    fn load(path: PathBuf) -> Self {
        let jobs = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        Self {
            path,
            jobs: Mutex::new(jobs),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeSet<Job>> {
        self.jobs.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn save(&self, jobs: &BTreeSet<Job>) {
        let saved = serde_json::to_vec(jobs)
            .map_err(std::io::Error::from)
            .and_then(|bytes| {
                let temporary = self.path.with_file_name(".glitch-pending.json.tmp");
                std::fs::write(&temporary, bytes)?;
                std::fs::rename(&temporary, &self.path)
            });
        if let Err(error) = saved {
            tracing::warn!(%error, "ledger: the pending set could not be saved");
        }
    }

    fn add(&self, job: Job) {
        let mut jobs = self.lock();
        if jobs.insert(job) {
            self.save(&jobs);
        }
    }

    fn remove(&self, job: &Job) {
        let mut jobs = self.lock();
        if jobs.remove(job) {
            self.save(&jobs);
        }
    }

    fn all(&self) -> Vec<Job> {
        self.lock().iter().cloned().collect()
    }
}

pub struct LedgerService {
    ready: Result<Ready, String>,
    runs: Arc<Runs>,
    sessions_root: PathBuf,
    started: Instant,
    override_after: Duration,
}

/// What the HTTP router answers when a ledger operation fails.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub status: u16,
    pub message: String,
    /// Extra JSON fields (the native route's `mirror_path`).
    pub extra: Option<Value>,
}

impl Refusal {
    pub fn new(status: u16, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
            extra: None,
        }
    }

    pub fn not_found() -> Self {
        Self::new(404, "Not found")
    }
}

impl From<LedgerError> for Refusal {
    fn from(error: LedgerError) -> Self {
        let status = error.status();
        match error {
            LedgerError::NotFound => Self::not_found(),
            LedgerError::Io(_) | LedgerError::Index(_) => {
                tracing::warn!(%error, "ledger storage error");
                Self::new(status, "Board storage error")
            }
            other => Self::new(status, other.to_string()),
        }
    }
}

/// Legacy Glitch session JSON metadata (if an upgraded volume still holds
/// `/workspace/kb/glitch/<id>/session.json`).
#[derive(serde::Deserialize)]
struct LegacySession {
    #[serde(default)]
    user_id: Option<String>,
    #[serde(default)]
    investigation: Option<String>,
}

fn read_legacy_session(sessions_root: &Path, id: &str) -> Option<SessionFact> {
    if !valid_id(id) {
        return None;
    }
    let bytes = std::fs::read(sessions_root.join(id).join("session.json")).ok()?;
    let legacy: LegacySession = serde_json::from_slice(&bytes).ok()?;
    Some(SessionFact {
        user_id: legacy.user_id,
        investigation: legacy.investigation,
    })
}

struct Facts {
    runs: Arc<Runs>,
    sessions: PathBuf,
    session_lookup: Option<SessionLookup>,
}

fn run_state(status: RunStatus) -> RunState {
    match status {
        RunStatus::Running | RunStatus::Cancelling => RunState::Active,
        RunStatus::Completed => RunState::Completed,
        RunStatus::Findings => RunState::Findings,
        _ => RunState::Other,
    }
}

impl RunFacts for Facts {
    fn run(&self, run_id: &str) -> Option<RunFact> {
        let run = self.runs.get(run_id).ok()?;
        Some(RunFact {
            user_id: run.user_id,
            state: run_state(run.status),
            session_id: run.session,
            investigation: run.investigation,
        })
    }

    fn session(&self, session_id: &str) -> Option<SessionFact> {
        if let Some(lookup) = &self.session_lookup
            && let Some(fact) = lookup(session_id)
        {
            return Some(fact);
        }
        read_legacy_session(&self.sessions, session_id)
    }

    fn has_report(&self, run_id: &str, name: &str) -> bool {
        self.runs
            .files(run_id)
            .is_ok_and(|files| files.iter().any(|file| file == name))
    }
}

struct Reports(Arc<Runs>);

impl ReportReader for Reports {
    fn read(
        &self,
        run_id: &str,
        name: &str,
        offset: u64,
        max: usize,
    ) -> Result<ReportChunk, String> {
        let bytes = self
            .0
            .file(run_id, name)
            .map_err(|_| "No such report".to_owned())?;
        let total = bytes.len();
        let start = usize::try_from(offset).unwrap_or(usize::MAX).min(total);
        let end = start.saturating_add(max).min(total);
        Ok(ReportChunk {
            text: String::from_utf8_lossy(&bytes[start..end]).into_owned(),
            offset: start as u64,
            total: total as u64,
        })
    }
}

struct RunRequests(Arc<Runs>);

impl RunRequestValidator for RunRequests {
    fn validate(&self, request: &RunRequestFields) -> Result<ValidatedRunRequest, String> {
        requested::check(self.0.harnesses(), &proposal(request)).map(|checked| {
            ValidatedRunRequest {
                needs_engagement: checked.needs_engagement,
                target_host: checked.target_host,
            }
        })
    }
}

fn proposal(request: &RunRequestFields) -> Proposal<'_> {
    Proposal {
        harness: &request.harness,
        target: &request.target,
        mode: request.mode.as_deref(),
        instruction: &request.instruction,
    }
}

fn view_proposal(view: &RunRequestView) -> Proposal<'_> {
    Proposal {
        harness: &view.harness,
        target: &view.target,
        mode: view.mode.as_deref(),
        instruction: &view.instruction,
    }
}

fn stopped(run: &Run) -> bool {
    matches!(run.status, RunStatus::Cancelling | RunStatus::Cancelled)
        || (run.status == RunStatus::Failed && run.exit_code.is_none())
}

fn status_word(status: RunStatus) -> Option<String> {
    serde_json::to_value(status)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
}

fn run_info(runs: &Runs, run: &Run) -> Option<RunInfo> {
    Some(RunInfo {
        id: run.id.clone(),
        harness: run.harness.clone(),
        target: run.target.clone(),
        params: run.params.clone(),
        dir: runs.directory(&run.id).ok()?,
        status: status_word(run.status),
    })
}

fn target(run_or_session_user: Option<&str>, investigation: Option<&str>) -> Option<ImportTarget> {
    Some(ImportTarget {
        user_id: run_or_session_user?.to_owned(),
        investigation: investigation?.to_owned(),
    })
}

fn private_dir(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
}

fn clear_tokens(dir: &Path) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let temporary =
            name.starts_with('.') && Path::new(&name).extension().is_some_and(|ext| ext == "tmp");
        if valid_id(&name) || temporary {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

fn boot_id(path: &Path) -> String {
    std::fs::read_to_string(path)
        .ok()
        .map(|text| text.trim().to_owned())
        .filter(|id| !id.is_empty())
        .unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string())
}

async fn import_end(importer: &Importer, runs: &Runs, run: &Run) -> bool {
    let (Some(target), Some(info)) = (
        target(run.user_id.as_deref(), run.investigation.as_deref()),
        run_info(runs, run),
    ) else {
        return true;
    };
    match importer.import_run_end(&target, &info).await {
        Ok(report) => {
            tracing::info!(run = %run.id, appended = report.appended, gaps = report.gaps, "ledger: run imported");
            true
        }
        Err(LedgerError::NotFound) => true,
        Err(error) => {
            tracing::warn!(%error, run = %run.id, "ledger: run-end import failed; retried later");
            false
        }
    }
}

async fn import_pass(importer: &Importer, runs: &Runs, sessions_root: &Path) {
    let quiet =
        |error: &LedgerError| matches!(error, LedgerError::ReadOnly(_) | LedgerError::NotFound);
    for entry in std::fs::read_dir(sessions_root)
        .into_iter()
        .flatten()
        .flatten()
    {
        let id = entry.file_name().to_string_lossy().into_owned();
        let Some(session) = read_legacy_session(sessions_root, &id) else {
            continue;
        };
        let Some(target) = target(session.user_id.as_deref(), session.investigation.as_deref())
        else {
            continue;
        };
        if let Err(error) = importer.import_session(&target, sessions_root, &id).await
            && !quiet(&error)
        {
            tracing::warn!(%error, session = %id, "ledger: session import failed");
        }
    }
    for id in runs.active_ids() {
        let Ok(run) = runs.get(&id) else { continue };
        let (Some(target), Some(info)) = (
            target(run.user_id.as_deref(), run.investigation.as_deref()),
            run_info(runs, &run),
        ) else {
            continue;
        };
        if let Err(error) = importer.import_run_tools(&target, &info, false).await
            && !quiet(&error)
        {
            tracing::warn!(%error, run = %id, "ledger: run tool import failed");
        }
    }
}

/// The Dyson agent's view of the Board in one conversation bound to an
/// investigation.
pub struct AgentLedger {
    tools: Arc<ToolSet>,
    principal: Principal,
    schemas: Vec<Value>,
}

impl AgentLedger {
    pub fn has(&self, name: &str) -> bool {
        tool_names(&self.principal).contains(name)
    }

    pub fn schemas(&self) -> &[Value] {
        &self.schemas
    }

    /// Call one Board tool with parsed JSON arguments. The result's untrusted
    /// strings are already wrapped in `<tool-output untrusted="true">` by the
    /// ledger toolset.
    pub async fn call_value(&self, name: &str, arguments: &Value) -> Result<String, String> {
        match self.tools.call(&self.principal, name, arguments).await {
            Ok(result) => Ok(result.to_string()),
            Err(error) => Err(format!("{} (board error {})", error.message, error.code)),
        }
    }
}

impl LedgerService {
    /// A service with no ledger, answering `reason`.
    pub fn unavailable(runs: Arc<Runs>, sessions_root: PathBuf, reason: &str) -> Arc<Self> {
        Arc::new(Self {
            ready: Err(reason.to_owned()),
            runs,
            sessions_root,
            started: Instant::now(),
            override_after: OVERRIDE_AFTER,
        })
    }

    /// Open the ledger and start its socket and background tasks. Never
    /// fails: a ledger that cannot open is reported by its routes as 503.
    #[allow(clippy::too_many_lines)]
    pub async fn start(settings: Settings, runs: Arc<Runs>, sessions_root: PathBuf) -> Arc<Self> {
        let started = Instant::now();
        let ready = Self::open(&settings, &runs, &sessions_root).await;
        if let Err(reason) = &ready {
            tracing::warn!(%reason, "the ledger is not available");
        }
        let service = Arc::new(Self {
            ready,
            runs: Arc::clone(&runs),
            sessions_root,
            started,
            override_after: settings.override_after,
        });
        let Ok(ready) = &service.ready else {
            return service;
        };
        if let Some(path) = &settings.socket {
            match bind_socket(path) {
                Ok(listener) => {
                    tokio::spawn(serve_socket(
                        listener,
                        Arc::clone(&ready.tools),
                        Arc::clone(&ready.capabilities),
                        SocketOptions::default(),
                        std::future::pending(),
                    ));
                }
                Err(error) => {
                    tracing::warn!(%error, socket = %path.display(), "the ledger socket is not served");
                }
            }
        }
        let handle = tokio::runtime::Handle::current();
        let weak: Weak<Self> = Arc::downgrade(&service);
        runs.attach_ledger(RunLedger {
            capabilities: Arc::clone(&ready.capabilities),
            cap_dir: ready.cap_dir.clone(),
            ended: Box::new(move |run| {
                let Some(service) = weak.upgrade() else {
                    return;
                };
                handle.spawn(async move { service.run_ended(run).await });
            }),
        });
        let mut gate = ready.ledger.gate_changes();
        let weak = Arc::downgrade(&service);
        tokio::spawn(async move {
            while gate.changed().await.is_ok() {
                let open = *gate.borrow_and_update();
                let Some(service) = weak.upgrade() else {
                    return;
                };
                if open {
                    service.retry_pending().await;
                }
            }
        });
        if let Some(source) = ready.mirror_source.clone() {
            let seen = Arc::clone(&ready.mirror_seen);
            let fetch = move || {
                let source = Arc::clone(&source);
                let seen = Arc::clone(&seen);
                async move {
                    let body = source()?;
                    seen.store(true, Ordering::SeqCst);
                    Ok(body)
                }
            };
            tokio::spawn(poll_mirror(
                Arc::clone(&ready.ledger),
                fetch,
                settings.mirror_every,
                std::future::pending(),
            ));
        }
        let (weak, every) = (Arc::downgrade(&service), settings.import_every);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(every).await;
                let Some(service) = weak.upgrade() else {
                    return;
                };
                let Ok(ready) = &service.ready else { return };
                import_pass(&ready.importer, &service.runs, &service.sessions_root).await;
                service.retry_pending().await;
            }
        });
        service
    }

    #[allow(clippy::cognitive_complexity)]
    async fn open(
        settings: &Settings,
        runs: &Arc<Runs>,
        sessions_root: &Path,
    ) -> Result<Ready, String> {
        let instance_id = settings
            .instance_id
            .clone()
            .filter(|id| !id.trim().is_empty())
            .ok_or_else(|| "this VM's Swarm instance ID is not known yet".to_owned())?;
        let facts = Arc::new(Facts {
            runs: Arc::clone(runs),
            sessions: sessions_root.to_path_buf(),
            session_lookup: settings.session_lookup.clone(),
        });
        let ledger = Ledger::open(Config {
            root: settings.root.clone(),
            state_dir: settings.state_dir.clone(),
            index_path: settings.state_dir.join("index.sqlite"),
            instance_id,
            facts,
            limits: Limits::default(),
            boot_id: boot_id(&settings.boot_id_file),
        })
        .await
        .map_err(|error| format!("the board could not be opened: {error}"))?;
        let ledger = Arc::new(ledger);
        if let Err(error) = ledger.open_gate(RestoreSignal::Pending).await {
            tracing::warn!(%error, "the ledger gate could not be tried");
        }
        if let Some(parent) = settings.cap_dir.parent()
            && let Err(error) = private_dir(parent)
        {
            tracing::warn!(%error, dir = %parent.display(), "the ledger capability directory is unavailable");
        }
        if let Err(error) = private_dir(&settings.cap_dir) {
            tracing::warn!(%error, dir = %settings.cap_dir.display(), "the ledger capability directory is unavailable");
        }
        clear_tokens(&settings.cap_dir);
        let tools = Arc::new(
            ToolSet::new(Arc::clone(&ledger), Arc::new(Reports(Arc::clone(runs))))
                .with_run_requests(Arc::new(RunRequests(Arc::clone(runs)))),
        );
        let importer = Arc::new(Importer::new(
            Arc::clone(&ledger),
            settings.state_dir.join("cursors.json"),
            ImportLimits::default(),
        ));
        Ok(Ready {
            ledger,
            tools,
            capabilities: Arc::new(Capabilities::new()),
            importer,
            cap_dir: settings.cap_dir.clone(),
            mirror_seen: Arc::new(AtomicBool::new(false)),
            mirror_source: settings.mirror_source.clone(),
            pending: Pending::load(settings.state_dir.join("glitch-pending.json")),
        })
    }

    pub fn available(&self) -> bool {
        self.ready.is_ok()
    }

    fn ready(&self) -> Result<&Ready, Refusal> {
        self.ready
            .as_ref()
            .map_err(|reason| Refusal::new(503, format!("The board is not available: {reason}")))
    }

    pub fn ledger(&self) -> Result<&Arc<Ledger>, Refusal> {
        self.ready().map(|ready| &ready.ledger)
    }

    /// Immediately apply the current in-process mirror status (called right
    /// after `/api/admin/configure` reports restore complete or after a state
    /// flush so the gate opens without waiting for the next poll tick).
    pub async fn sync_mirror_now(&self) {
        let Ok(ready) = self.ready() else { return };
        let Some(source) = &ready.mirror_source else {
            return;
        };
        let Ok(body) = source() else { return };
        ready.mirror_seen.store(true, Ordering::SeqCst);
        let status = MirrorStatus::parse(&body);
        if let Err(error) = ready.ledger.apply_mirror_status(status).await {
            tracing::warn!(%error, "ledger: immediate mirror sync failed");
        }
    }

    pub async fn check_filing(
        &self,
        user: &str,
        home: &str,
        read: &[String],
    ) -> Result<(), Refusal> {
        let ledger = self.ledger()?;
        if let Gate::ReadOnly { reason } = ledger.gate() {
            return Err(Refusal::new(
                409,
                format!("the board is read-only: {reason}"),
            ));
        }
        let viewer = Viewer::operator(user)?;
        let unknown = || Refusal::new(404, "Unknown investigation");
        ledger
            .investigation(&viewer, home)
            .await
            .map_err(|_| unknown())?;
        if read.len() > MAX_READ {
            return Err(Refusal::new(
                400,
                format!("Grant at most {MAX_READ} more investigations"),
            ));
        }
        let mut seen = BTreeSet::new();
        for other in read {
            if other == home || !seen.insert(other) {
                return Err(Refusal::new(
                    400,
                    "Each granted investigation once, not the run's own",
                ));
            }
            ledger
                .investigation(&viewer, other)
                .await
                .map_err(|_| unknown())?;
        }
        Ok(())
    }

    pub async fn run_started(&self, run: &Run, read: &[String]) {
        let (Ok(ready), Some(target)) = (
            self.ready(),
            target(run.user_id.as_deref(), run.investigation.as_deref()),
        ) else {
            return;
        };
        if !read.is_empty() {
            let granted = match Caller::operator(&target.user_id) {
                Ok(operator) => ready
                    .ledger
                    .grant_read(&operator, &target.investigation, &run.id, read)
                    .await
                    .map(|_| ()),
                Err(error) => Err(error),
            };
            if let Err(error) = granted {
                tracing::warn!(%error, run = %run.id, "ledger: read grant not recorded; the run's capability is revoked");
                if let Err(error) = ready.capabilities.revoke_run_file(&ready.cap_dir, &run.id) {
                    tracing::warn!(%error, run = %run.id, "could not remove a ledger token file");
                }
            }
        }
        if !self.link(ready, run).await {
            ready.pending.add(Job::Link(run.id.clone()));
        }
    }

    async fn link(&self, ready: &Ready, run: &Run) -> bool {
        let (Some(target), Some(info)) = (
            target(run.user_id.as_deref(), run.investigation.as_deref()),
            run_info(&self.runs, run),
        ) else {
            return true;
        };
        let handoff = run
            .params
            .get("mantis_run")
            .and_then(Value::as_str)
            .and_then(|id| self.runs.get(id).ok())
            .and_then(|mantis| run_info(&self.runs, &mantis));
        match ready
            .importer
            .link_run(&target, &info, handoff.as_ref())
            .await
        {
            Ok(_) | Err(LedgerError::NotFound) => true,
            Err(error) => {
                tracing::warn!(%error, run = %run.id, "ledger: run not linked; retried later");
                false
            }
        }
    }

    async fn run_ended(&self, run: Run) {
        let Ok(ready) = self.ready() else { return };
        if !import_end(&ready.importer, &self.runs, &run).await {
            ready.pending.add(Job::RunEnd(run.id.clone()));
        }
    }

    pub async fn retry_pending(&self) {
        let Ok(ready) = self.ready() else { return };
        if !ready.ledger.gate().writable() {
            return;
        }
        for job in ready.pending.all() {
            let (Job::RunEnd(id) | Job::Link(id)) = &job;
            let done = match self.runs.get(id) {
                Err(_) => true,
                Ok(run) => match job {
                    Job::RunEnd(_) => import_end(&ready.importer, &self.runs, &run).await,
                    Job::Link(_) => self.link(ready, &run).await,
                },
            };
            if done {
                ready.pending.remove(&job);
            }
        }
    }

    /// Link a Dyson conversation to an investigation.
    pub async fn link_session(&self, user: &str, investigation: &str, session_id: &str) {
        let Ok(ledger) = self.ledger() else { return };
        let sid = ledger_session_id(session_id);
        if let Err(error) = ledger.link_session(user, investigation, &sid).await {
            tracing::warn!(%error, session = %sid, "ledger: session not linked");
        }
    }

    /// The ledger's tools for one Dyson conversation filed in an investigation,
    /// with its per-session write budget (200 writes for the session's life,
    /// counted from the ledger after a restart).
    pub async fn agent_tools(
        &self,
        user: &str,
        session_id: &str,
        investigation: &str,
    ) -> Option<AgentLedger> {
        let ready = self.ready.as_ref().ok()?;
        let sid = ledger_session_id(session_id);
        let budget = ready
            .ledger
            .session_budget(user, investigation, &sid)
            .await
            .ok()?;
        let principal =
            Principal::session(user, &sid, investigation, Vec::new(), true, Some(budget)).ok()?;
        let schemas = tool_schemas(&principal)["tools"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        Some(AgentLedger {
            tools: Arc::clone(&ready.tools),
            principal,
            schemas,
        })
    }

    /// The tool set and the attachment's principal, for `/internal/ledger/mcp`:
    /// the stricter of the attachment's own event and what Swarm stamped on
    /// the call (`role`, `evidence`).
    pub async fn attachment(
        &self,
        user: &str,
        attachment_id: &str,
        role: AttachedRole,
        evidence: bool,
    ) -> Result<(Arc<ToolSet>, Principal), Refusal> {
        let ready = self.ready()?;
        let attachment = ready
            .ledger
            .attachment(user, attachment_id)
            .await?
            .narrowed(role, evidence);
        Ok((
            Arc::clone(&ready.tools),
            Principal::attachment(&attachment)?,
        ))
    }

    pub async fn run_requests(
        &self,
        viewer: &Viewer,
        investigation: &str,
    ) -> Result<Vec<RunRequestView>, Refusal> {
        Ok(self.ledger()?.run_requests(viewer, investigation).await?)
    }

    pub async fn approve_run_request(
        &self,
        user: &str,
        investigation: &str,
        event_id: &str,
        engagement: Option<Value>,
    ) -> Result<(RunRequestView, Run), Refusal> {
        let ledger = self.ledger()?;
        let viewer = Viewer::operator(user)?;
        let operator = Caller::operator(user)?;
        let view = ledger.run_request(&viewer, investigation, event_id).await?;
        if view.decided() {
            return Err(Refusal::new(409, "That run request is already decided"));
        }
        if !view.pending() {
            return Err(Refusal::new(
                409,
                format!(
                    "That run request can no longer be approved ({})",
                    view.stale_reason
                        .as_deref()
                        .unwrap_or("stale")
                        .replace('_', " ")
                ),
            ));
        }
        let runs = Arc::clone(&self.runs);
        let stored = view.clone();
        let request = tokio::task::spawn_blocking(move || {
            requested::approved(
                runs.harnesses(),
                &view_proposal(&stored),
                engagement.as_ref(),
            )
        })
        .await
        .map_err(|_| Refusal::new(500, "The request could not be checked"))?
        .map_err(|message| Refusal::new(422, message))?;
        let runs = Arc::clone(&self.runs);
        let undo_runs = Arc::clone(&self.runs);
        let (user, home, event) = (
            user.to_owned(),
            investigation.to_owned(),
            event_id.to_owned(),
        );
        let (view, run) = ledger
            .decide_run_request(
                &operator,
                investigation,
                event_id,
                RunDecision::Approve,
                |locked| async move {
                    if view_proposal(&locked) != view_proposal(&view) {
                        return Err(Refusal::new(409, "The run request changed"));
                    }
                    tokio::task::spawn_blocking(move || {
                        if let Some(existing) = runs.list(None).into_iter().find(|run| {
                            run.request_event.as_deref() == Some(event.as_str()) && !stopped(run)
                        }) {
                            return Err(Refusal::new(
                                409,
                                format!(
                                    "Run {} was already started from this request",
                                    existing.id
                                ),
                            ));
                        }
                        let owner = Owner {
                            session: None,
                            user_id: Some(&user),
                            investigation: Some(&home),
                            read: &[],
                            request_event: Some(&event),
                        };
                        match runs.start_as(&request, owner) {
                            Ok(run) => Ok((run.id.clone(), run)),
                            Err(RunError::Invalid(message)) => Err(Refusal::new(422, message)),
                            Err(RunError::NotFound) => Err(Refusal::not_found()),
                            Err(RunError::Io(error)) => {
                                tracing::warn!(%error, "run storage error");
                                Err(Refusal::new(500, "Storage error"))
                            }
                        }
                    })
                    .await
                    .map_err(|_| Refusal::new(500, "Could not start the run"))?
                },
                |run: Run| {
                    if let Err(error) = undo_runs.cancel(&run.id) {
                        tracing::warn!(?error, run = %run.id, "could not stop a run whose approval was not recorded");
                    }
                },
            )
            .await?;
        let run = run.ok_or_else(|| Refusal::new(500, "Could not start the run"))?;
        Ok((view, run))
    }

    pub async fn reject_run_request(
        &self,
        user: &str,
        investigation: &str,
        event_id: &str,
    ) -> Result<RunRequestView, Refusal> {
        let ledger = self.ledger()?;
        let operator = Caller::operator(user)?;
        let (view, _) = ledger
            .decide_run_request(
                &operator,
                investigation,
                event_id,
                RunDecision::Reject,
                |_| async { Err::<(String, ()), Refusal>(Refusal::new(500, "Nothing to start")) },
                |()| {},
            )
            .await?;
        Ok(view)
    }

    pub async fn status(&self, viewer: &Viewer) -> Result<Value, Refusal> {
        let ready = self.ready()?;
        let status = ready.ledger.status_for(viewer).await;
        let mut mirrors = Vec::new();
        for investigation in ready.ledger.list_investigations(viewer).await? {
            mirrors.push(ready.ledger.mirror_view(viewer, &investigation.id).await?);
        }
        let waited = self.started.elapsed();
        let mut out = serde_json::to_value(&status).unwrap_or_default();
        out["available"] = json!(true);
        out["mirror"] = json!({
            "known": ready.mirror_seen.load(Ordering::SeqCst),
            "investigations": mirrors,
        });
        out["capture"] = json!(ready.importer.cursors_for(viewer));
        out["override"] = json!({
            "allowed": !status.gate.writable() && waited >= self.override_after,
            "after_seconds": self.override_after.saturating_sub(waited).as_secs(),
        });
        Ok(out)
    }

    pub async fn override_gate(&self, user: &str) -> Result<(), Refusal> {
        let ledger = self.ledger()?;
        if ledger.gate().writable() {
            return Ok(());
        }
        if self.started.elapsed() < self.override_after {
            return Err(Refusal::new(
                409,
                "The override is offered only after the board has waited 10 minutes for the restore status",
            ));
        }
        ledger
            .open_gate(RestoreSignal::OperatorOverride {
                user_id: user.to_owned(),
            })
            .await?;
        self.retry_pending().await;
        Ok(())
    }

    pub async fn attachments(
        &self,
        viewer: &Viewer,
        investigation: &str,
    ) -> Result<Vec<AttachmentView>, Refusal> {
        Ok(self.ledger()?.attachments(viewer, investigation).await?)
    }

    pub async fn native_call(
        &self,
        viewer: &Viewer,
        investigation: &str,
        event_id: &str,
    ) -> Result<String, Refusal> {
        let ledger = self.ledger()?;
        let event = ledger.read_event(viewer, event_id).await?;
        if event.investigation() != investigation {
            return Err(Refusal::not_found());
        }
        if event.kind != EventKind::ToolCall {
            return Err(Refusal::new(404, "Not a tool call"));
        }
        let field = |key: &str| event.data.get(key).and_then(Value::as_str);
        let readable = match (field("session_id"), field("run_id")) {
            (Some(session), _) => ledger.session_readable(viewer, session),
            (None, Some(run)) => ledger.run_readable(viewer, run),
            (None, None) => false,
        };
        if !readable {
            return Err(Refusal::not_found());
        }
        let (runs, sessions, handle) = (
            Arc::clone(&self.runs),
            self.sessions_root.clone(),
            tokio::runtime::Handle::current(),
        );
        tokio::task::spawn_blocking(move || handle.block_on(native::read(&runs, &sessions, &event)))
            .await
            .map_err(|_| Refusal::new(500, "The source could not be read"))?
    }
}

mod native;

/// Map an arbitrary Dyson conversation ID to the 32-hex session ID format
/// `dyson-cyber-ledger` requires (`valid_id`). Valid 32-hex IDs pass through
/// unchanged; any other chat ID is hashed deterministically.
pub fn ledger_session_id(chat_id: &str) -> String {
    if valid_id(chat_id) {
        chat_id.to_owned()
    } else {
        let mut h = Sha256::new();
        h.update(b"dyson-chat:");
        h.update(chat_id.as_bytes());
        let mut out = hex::encode(h.finalize());
        out.truncate(32);
        out
    }
}

fn sha256_hex(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use dyson_cyber_ledger::NewInvestigation;

    use super::*;

    fn test_settings(dir: &Path, mirror_source: Option<MirrorSource>) -> Settings {
        std::fs::write(dir.join("boot_id"), "test-boot\n").unwrap();
        Settings {
            root: dir.join("kb/ledger"),
            state_dir: dir.join(".glitch-ledger"),
            instance_id: Some("inst-test".into()),
            boot_id_file: dir.join("boot_id"),
            socket: Some(dir.join("run/ledger.sock")),
            cap_dir: dir.join("run/cap"),
            mirror_source,
            session_lookup: None,
            override_after: Duration::ZERO,
            import_every: Duration::from_millis(100),
            mirror_every: Duration::from_millis(100),
        }
    }

    #[tokio::test]
    async fn in_process_mirror_source_opens_gate_and_serves_socket_capabilities() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let launchers = dir.join("launchers");
        std::fs::create_dir(&launchers).unwrap();
        let mantis = launchers.join("mantis");
        std::fs::write(&mantis, "#!/bin/sh\nsleep 0.2\nexit 0\n").unwrap();
        std::fs::set_permissions(&mantis, std::fs::Permissions::from_mode(0o755)).unwrap();

        let runs = Arc::new(
            Runs::new(dir.join("kb/testing"), crate::tools::all())
                .unwrap()
                .with_launchers(Some(launchers)),
        );
        let status_json = Arc::new(Mutex::new(json!({
            "configured_since_start": true,
            "restore": "complete",
            "restore_id": "0123456789abcdef0123456789abcdef",
            "receipts": {},
            "diverged": []
        })));
        let source: MirrorSource = {
            let status_json = Arc::clone(&status_json);
            Arc::new(move || Ok(status_json.lock().unwrap().clone()))
        };
        let service = LedgerService::start(
            test_settings(dir, Some(source)),
            Arc::clone(&runs),
            dir.join("sessions"),
        )
        .await;
        service.sync_mirror_now().await;
        let ledger = service.ledger().unwrap();
        assert!(ledger.gate().writable());

        let alice = Caller::operator("alice").unwrap();
        let inv = ledger
            .create_investigation(
                &alice,
                NewInvestigation {
                    title: "Test inv".into(),
                    target_description: "shop.example.com".into(),
                    program: None,
                },
            )
            .await
            .unwrap();
        service.check_filing("alice", &inv.id, &[]).await.unwrap();

        let agent = service
            .agent_tools("alice", "chat-1", &inv.id)
            .await
            .expect("agent tools available");
        assert!(agent.has("board_status"));
        assert!(!agent.has("request_run"));
        let status_out = agent.call_value("board_status", &json!({})).await.unwrap();
        assert!(status_out.contains(&inv.id));

        // Start a run filed in the investigation and verify cap file minted then revoked.
        let run = runs
            .start_as(
                &json!({"harness": "mantis", "repository": "acme/api", "branch": "main"}),
                Owner {
                    session: Some("chat-1"),
                    user_id: Some("alice"),
                    investigation: Some(&inv.id),
                    read: &[],
                    request_event: None,
                },
            )
            .unwrap();
        let cap_path = dir.join("run/cap").join(&run.id);
        assert!(cap_path.exists());
        let mode = std::fs::metadata(&cap_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        // Wait for run completion and verify capability file is removed.
        for _ in 0..100 {
            if !runs.get(&run.id).unwrap().active() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(!cap_path.exists());
    }
}

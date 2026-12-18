//! Runs: several tests at once per VM, within limits.
//!
//! Each harness says how many of its own runs may be active at once
//! ([`Harness::max_concurrent`], 1 unless it allows more), and the VM takes
//! at most [`MAX_ACTIVE_RUNS`] across all harnesses. A fast scan therefore
//! never waits behind a long one of another tool. Active runs are tracked by
//! id, and every signal goes to the process group of the run it names.
//!
//! Each run has its own directory, `<root>/<id>/`, holding `run.json`,
//! `output.log` and whatever the harness writes (its reports). The root is
//! `/workspace/kb/testing`, which the sidecar already mirrors to Swarm. The
//! harness runs in its own process group with the run directory as its
//! working directory; cancelling sends the group SIGTERM, then SIGKILL after
//! 15 seconds. A run left running when Glitch stopped is marked
//! interrupted when it starts again, and its recorded process group is
//! killed if it is still that run's (its members carry the run's
//! `DYSON_TEST_WORKDIR`): a harness's group outlives Glitch.
//!
//! Killing a launcher does not stop its containers. Every scanner container
//! is labelled `glitch.run=<run id>` (deploy/glitch/glitch_sandbox.py)
//! and Strix labels its sandbox `strix-run-id=<STRIX_RUN_ID>`; once a run
//! ends (or is SIGKILLed) its labelled containers are removed, and at startup
//! every container carrying either label is (no run is active then). Docker
//! is called with a time limit, never under the lock, and may be absent.
//!
//! A run filed in a ledger investigation ([`Owner::investigation`]) gets a
//! ledger capability before its launcher starts: a token file
//! `<cap dir>/<run id>` (mode 0600) the launcher names to its MCP bridge,
//! minted through [`RunLedger`]. The token is never in the launcher's
//! environment, argv, `run.json` or output. `finish` revokes it and removes
//! the file before anything else, then hands the ended run to the ledger.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use dyson_cyber_ledger::{Capabilities, Grant, RUN_WRITE_BUDGET, Subject};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::tools::{Harness, Launch};

/// The latest output shown for a run.
pub const OUTPUT_TAIL: u64 = 128 * 1024;

/// A stretch of a run's output: `bytes` sit at `start..end` in `output.log`,
/// and `end` is the offset to ask from next.
#[derive(Debug)]
pub struct OutputChunk {
    pub start: u64,
    pub end: u64,
    pub bytes: Vec<u8>,
}
/// Reports larger than this are left in the workspace.
pub const MAX_REPORT: u64 = 8 * 1024 * 1024;
const REPORT_SUFFIXES: [&str; 6] = ["md", "json", "jsonl", "html", "csv", "sarif"];
const KILL_AFTER: Duration = Duration::from_secs(15);
/// The longest one `docker` call made while sweeping containers may take.
const DOCKER_TIMEOUT: Duration = Duration::from_secs(30);
/// The container labels that name a run: Glitch's scanners, Strix's sandbox.
const RUN_LABELS: [&str; 2] = ["glitch.run", "strix-run-id"];
/// OpenHack pentest container labels (the runner spawns proxy/agent containers
/// directly via the Docker socket with `ph4.job`).
const OPENHACK_CONTAINER_LABELS: [&str; 2] = ["ph4.job", "openhack.pentest"];
/// Docker network labels / names created for OpenHack pentests.
const OPENHACK_NETWORK_LABELS: [&str; 2] = ["ph4.job", "glitch.run"];
const OPENHACK_RUNNER_NETWORK: &str = "openhack-runner";
/// Active runs per VM, across all harnesses.
pub const MAX_ACTIVE_RUNS: usize = 6;

/// A run's lifecycle. Serialized as the lowercase names the UI and the
/// older Python service use; a record with any other status fails to
/// load (and is logged) rather than being read as something it is not.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RunStatus {
    Running,
    Cancelling,
    Cancelled,
    /// Glitch stopped while the run was active.
    Interrupted,
    Completed,
    Findings,
    /// The harness stopped at a budget ceiling with resumable state.
    Paused,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Run {
    pub id: String,
    pub harness: String,
    pub target: String,
    pub mode: String,
    #[serde(default)]
    pub instruction: String,
    /// The harness's own run fields ([`crate::tools::Launch::params`]).
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub params: Value,
    pub status: RunStatus,
    pub started_at: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The agent session that started the run; `None` when a person did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// The harness's process group while the run is active, so a restarted
    /// Glitch can stop what the old one left running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pgid: Option<i32>,
    /// The user Swarm stamped on the request that started the run (or on
    /// the session that did); `None` for a local caller and older runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_id: Option<String>,
    /// The ledger investigation the run was filed in at creation, never
    /// changed afterwards. The ledger's `run_linked` is the record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub investigation: Option<String>,
    /// The ledger `run_request` event this run was approved from, when an
    /// attached analyst proposed it and the operator approved it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_event: Option<String>,
}

impl Run {
    pub fn active(&self) -> bool {
        matches!(self.status, RunStatus::Running | RunStatus::Cancelling)
    }
}

#[derive(Debug)]
pub enum RunError {
    /// Shown to the caller as is (400).
    Invalid(String),
    NotFound,
    Io(std::io::Error),
}

impl From<std::io::Error> for RunError {
    fn from(error: std::io::Error) -> Self {
        if error.kind() == std::io::ErrorKind::NotFound {
            Self::NotFound
        } else {
            Self::Io(error)
        }
    }
}

/// Who starts a run, and the ledger investigation it is filed in.
#[derive(Debug, Clone, Copy, Default)]
pub struct Owner<'a> {
    /// The agent session starting it; `None` for a person.
    pub session: Option<&'a str>,
    /// The stamped user (the operator's, or the session's).
    pub user_id: Option<&'a str>,
    /// Checked by the caller: one of `user_id`'s investigations.
    pub investigation: Option<&'a str>,
    /// More investigations the run's capability may read, checked by the
    /// caller (the user's own, recorded with `read_granted`).
    pub read: &'a [String],
    /// The `run_request` event the operator approved this run from.
    pub request_event: Option<&'a str>,
}

/// What runs filed in an investigation need from the ledger (wired by
/// `crate::ledger`).
pub struct RunLedger {
    pub capabilities: Arc<Capabilities>,
    /// `/run/glitch/cap`.
    pub cap_dir: PathBuf,
    /// A run with an investigation ended (its capability already revoked):
    /// import what it left. Must not block.
    pub ended: Box<dyn Fn(Run) + Send + Sync>,
}

/// An active run's harness and process group, keyed by run id.
struct Active {
    harness: &'static str,
    pgid: i32,
}

/// What Glitch reaches outside itself to clean up after a run.
#[derive(Clone)]
struct Host {
    /// The docker CLI.
    docker: PathBuf,
    /// procfs, to recognise a recorded process group.
    proc: PathBuf,
}

impl Host {
    fn system() -> Self {
        Self {
            // Unit tests never touch the machine's containers.
            docker: PathBuf::from(if cfg!(test) {
                "/nonexistent/glitch-test-docker"
            } else {
                "docker"
            }),
            proc: PathBuf::from("/proc"),
        }
    }
}

pub struct Runs {
    root: PathBuf,
    harnesses: Vec<Box<dyn Harness>>,
    active: Mutex<HashMap<String, Active>>,
    host: Host,
    /// Dev/test only: run `<dir>/<launcher name>` instead of the pinned launcher path.
    launchers: Option<PathBuf>,
    /// Root-only launcher env file path passed as `DYSON_LAUNCHER_ENV`.
    launcher_env_path: PathBuf,
    /// Root-only projected Swarm MCP file path passed as `DYSON_MCP_CONFIG`.
    mcp_config_path: PathBuf,
    /// Set once the ledger is up; runs without an investigation never use it.
    ledger: OnceLock<RunLedger>,
    /// Runs this start found active and marked interrupted.
    interrupted: Mutex<Vec<Run>>,
    /// Test hook: make the next [`Runs::save`] fail.
    #[cfg(test)]
    fail_next_save: std::sync::atomic::AtomicBool,
}

pub fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or_default()
}

pub fn valid_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

impl Runs {
    pub fn new(
        root: impl Into<PathBuf>,
        harnesses: Vec<Box<dyn Harness>>,
    ) -> std::io::Result<Self> {
        Self::open(root.into(), harnesses, Host::system())
    }

    fn open(root: PathBuf, harnesses: Vec<Box<dyn Harness>>, host: Host) -> std::io::Result<Self> {
        let runs = Self {
            root,
            harnesses,
            active: Mutex::new(HashMap::new()),
            host,
            launchers: None,
            launcher_env_path: PathBuf::from(crate::launcher_env::DEFAULT_LAUNCHER_ENV),
            mcp_config_path: PathBuf::from(crate::launcher_env::DEFAULT_MCP_CONFIG),
            ledger: OnceLock::new(),
            interrupted: Mutex::new(Vec::new()),
            #[cfg(test)]
            fail_next_save: std::sync::atomic::AtomicBool::new(false),
        };
        fs::create_dir_all(&runs.root)?;
        for mut run in runs.list(None) {
            if run.active() {
                if let Some(pgid) = run.pgid.filter(|&pgid| pgid > 1)
                    && group_is_run(&runs.host.proc, pgid, &runs.root.join(&run.id))
                {
                    tracing::warn!(run = %run.id, pgid, "stopping a run left running by the last Glitch");
                    // SAFETY: a process group whose members carry this run's
                    // working directory, so the one this service started.
                    unsafe { libc::kill(-pgid, libc::SIGKILL) };
                }
                run.status = RunStatus::Interrupted;
                run.finished_at = Some(now());
                run.pgid = None;
                runs.save(&run)?;
                runs.lock_interrupted().push(run);
            }
        }
        // No run is active yet: every labelled container and OpenHack pentest
        // network is left over.
        let host = runs.host.clone();
        std::thread::spawn(move || {
            let mut labels: Vec<String> = RUN_LABELS.into_iter().map(String::from).collect();
            labels.extend(OPENHACK_CONTAINER_LABELS.into_iter().map(String::from));
            sweep_containers(&host.docker, &labels);
            let net_labels: Vec<String> = OPENHACK_NETWORK_LABELS
                .into_iter()
                .map(String::from)
                .collect();
            sweep_networks(&host.docker, &net_labels, Some(OPENHACK_RUNNER_NETWORK));
        });
        Ok(runs)
    }

    /// Remove run `id`'s containers (and, when an `openhack` run ended with no
    /// other `openhack` run active, any OpenHack pentest containers and
    /// networks left behind by a SIGKILLed launcher). Blocking (bounded by
    /// docker's time limit): call it with no lock held.
    fn sweep(&self, id: &str, harness: Option<&str>) {
        if valid_id(id) {
            let mut labels: Vec<String> = RUN_LABELS
                .into_iter()
                .map(|label| format!("{label}={id}"))
                .collect();
            let sweep_openhack = harness == Some("openhack") && self.active_for("openhack") == 0;
            if sweep_openhack {
                labels.extend(OPENHACK_CONTAINER_LABELS.into_iter().map(String::from));
            }
            sweep_containers(&self.host.docker, &labels);
            if sweep_openhack {
                sweep_networks(
                    &self.host.docker,
                    &[format!("glitch.run={id}"), "ph4.job".to_owned()],
                    Some(OPENHACK_RUNNER_NETWORK),
                );
            }
        }
    }

    /// Run every launcher from `dir` instead (`/usr/local/bin/strix` ->
    /// `<dir>/strix`). For a laptop; never set in the guest.
    pub fn with_launchers(mut self, dir: Option<PathBuf>) -> Self {
        // Absolute: a relative program path would resolve against the run's
        // own working directory.
        self.launchers = dir.map(|dir| fs::canonicalize(&dir).unwrap_or(dir));
        self
    }

    /// Override the root-only launcher env and MCP config file paths
    /// announced to child processes.
    pub fn with_launcher_files(
        mut self,
        launcher_env_path: impl Into<PathBuf>,
        mcp_config_path: impl Into<PathBuf>,
    ) -> Self {
        self.launcher_env_path = launcher_env_path.into();
        self.mcp_config_path = mcp_config_path.into();
        self
    }

    pub fn harnesses(&self) -> &[Box<dyn Harness>] {
        &self.harnesses
    }

    fn lock_interrupted(&self) -> std::sync::MutexGuard<'_, Vec<Run>> {
        self.interrupted.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Wire the ledger in (once). Runs this start found interrupted lose
    /// their token files (a restart forgot every capability already) and
    /// are handed to `ended`.
    pub fn attach_ledger(&self, ledger: RunLedger) {
        if self.ledger.set(ledger).is_err() {
            return;
        }
        let Some(ledger) = self.ledger.get() else {
            return;
        };
        let interrupted = std::mem::take(&mut *self.lock_interrupted());
        for run in interrupted {
            ledger.capabilities.revoke_run(&run.id);
            if let Err(error) = dyson_cyber_ledger::remove_token_file(&ledger.cap_dir, &run.id) {
                tracing::warn!(%error, run = %run.id, "could not remove a ledger token file");
            }
            if run.investigation.is_some() {
                (ledger.ended)(run);
            }
        }
    }

    /// Ids of the runs active now.
    pub fn active_ids(&self) -> Vec<String> {
        self.lock_active().keys().cloned().collect()
    }

    pub fn directory(&self, id: &str) -> Result<PathBuf, RunError> {
        if valid_id(id) {
            Ok(self.root.join(id))
        } else {
            Err(RunError::NotFound)
        }
    }

    fn save(&self, run: &Run) -> std::io::Result<()> {
        #[cfg(test)]
        if self
            .fail_next_save
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            return Err(std::io::Error::other("injected save failure"));
        }
        let dir = self.root.join(&run.id);
        let temporary = dir.join("run.json.tmp");
        fs::write(&temporary, serde_json::to_vec(run)?)?;
        fs::rename(temporary, dir.join("run.json"))
    }

    pub fn get(&self, id: &str) -> Result<Run, RunError> {
        let bytes = fs::read(self.directory(id)?.join("run.json"))?;
        let run = serde_json::from_slice(&bytes).map_err(|e| RunError::Io(e.into()))?;
        Ok(self.with_legacy_pause(run))
    }

    fn with_legacy_pause(&self, mut run: Run) -> Run {
        if run.harness == "mantis" && run.status == RunStatus::Failed {
            let scan = fs::read(self.root.join(&run.id).join("scan.json"))
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
            if scan
                .as_ref()
                .and_then(|value| value.get("exit_code"))
                .and_then(Value::as_i64)
                == Some(2)
            {
                run.status = RunStatus::Paused;
            }
        }
        run
    }

    fn lock_active(&self) -> std::sync::MutexGuard<'_, HashMap<String, Active>> {
        self.active.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Active runs in this VM, all harnesses.
    pub fn active_count(&self) -> usize {
        self.lock_active().len()
    }

    /// Active runs of the harness `id`.
    pub fn active_for(&self, harness: &str) -> usize {
        self.lock_active()
            .values()
            .filter(|a| a.harness == harness)
            .count()
    }

    /// Newest first; only `harness`'s runs when given.
    pub fn list(&self, harness: Option<&str>) -> Vec<Run> {
        let mut runs: Vec<Run> = fs::read_dir(&self.root)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| {
                let path = entry.path().join("run.json");
                let bytes = fs::read(&path).ok()?;
                serde_json::from_slice::<Run>(&bytes)
                    .map_err(|error| {
                        tracing::warn!(%error, record = %path.display(), "unreadable run record skipped");
                    })
                    .ok()
                    .map(|run| self.with_legacy_pause(run))
            })
            .filter(|run| harness.is_none_or(|h| run.harness == h))
            .collect();
        runs.sort_by(|a, b| b.started_at.total_cmp(&a.started_at));
        runs
    }

    /// Start a run of `request["harness"]` (default `strix`). `session` is
    /// the agent session starting it, `None` for a person. (Tests; the
    /// router and the agent use [`Runs::start_as`].)
    #[cfg(test)]
    pub fn start(
        self: &Arc<Self>,
        request: &Value,
        session: Option<&str>,
    ) -> Result<Run, RunError> {
        self.start_as(
            request,
            Owner {
                session,
                ..Owner::default()
            },
        )
    }

    /// [`Runs::start`] for `owner`. A run with an investigation gets its
    /// ledger capability file before the launcher starts.
    pub fn start_as(self: &Arc<Self>, request: &Value, owner: Owner<'_>) -> Result<Run, RunError> {
        let ledger = match owner.investigation {
            None => None,
            Some(_) if owner.user_id.is_none() => {
                return Err(RunError::Invalid(
                    "A run in an investigation needs a user".into(),
                ));
            }
            Some(_) => Some(self.ledger.get().ok_or_else(|| {
                RunError::Invalid("The board is not available in this VM".into())
            })?),
        };
        let id = request
            .get("harness")
            .and_then(Value::as_str)
            .unwrap_or("strix");
        let harness = self
            .harnesses
            .iter()
            .find(|h| h.id() == id)
            .ok_or_else(|| RunError::Invalid("Unknown harness".into()))?;
        let launch = harness.launch(request).map_err(RunError::Invalid)?;
        if let Some(source) = launch.params.get("resume_from").and_then(Value::as_str) {
            self.validate_mantis_resume(source, &launch)?;
        }
        if let Some(source) = launch.params.get("retest_run").and_then(Value::as_str) {
            self.validate_retest(source, &launch)?;
        }
        // Held until the run is recorded as active: the check and the insert
        // are one step, so two starts never both take the last slot.
        let mut active = self.lock_active();
        let limit = harness.max_concurrent().max(1);
        let running = active
            .values()
            .filter(|a| a.harness == harness.id())
            .count();
        if running >= limit {
            return Err(RunError::Invalid(if limit == 1 {
                format!("{} is already running in this VM", harness.label())
            } else {
                format!(
                    "{} already has {limit} runs active in this VM",
                    harness.label()
                )
            }));
        }
        if active.len() >= MAX_ACTIVE_RUNS {
            return Err(RunError::Invalid(format!(
                "This VM already has {MAX_ACTIVE_RUNS} runs active. Wait for one to finish"
            )));
        }
        let mut run = Run {
            id: uuid::Uuid::new_v4().simple().to_string(),
            harness: harness.id().into(),
            target: launch.target,
            mode: launch.mode,
            instruction: launch.instruction,
            params: launch.params,
            status: RunStatus::Running,
            started_at: now(),
            finished_at: None,
            exit_code: None,
            error: None,
            session: owner.session.map(str::to_owned),
            pgid: None,
            user_id: owner.user_id.map(str::to_owned),
            investigation: owner.investigation.map(str::to_owned),
            request_event: owner.request_event.map(str::to_owned),
        };
        let dir = self.root.join(&run.id);
        fs::create_dir(&dir)?;
        let output = File::create(dir.join("output.log"))?;
        // The capability exists before the launcher does: it names the file.
        if let (Some(ledger), Some(home), Some(user)) = (ledger, owner.investigation, owner.user_id)
        {
            let grant = Grant {
                subject: Subject::Run {
                    run_id: run.id.clone(),
                    harness: run.harness.clone(),
                },
                user_id: user.to_owned(),
                home: home.to_owned(),
                read_set: owner.read.iter().cloned().collect(),
                evidence: true,
                budget: RUN_WRITE_BUDGET,
                ttl: None,
            };
            if let Err(error) = ledger.capabilities.mint_run_file(&ledger.cap_dir, grant) {
                tracing::warn!(%error, run = %run.id, "could not issue a run's ledger capability");
                run.status = RunStatus::Failed;
                run.finished_at = Some(now());
                run.error = Some("Could not issue the run's board capability".into());
                self.save(&run)?;
                return Err(RunError::Invalid(
                    "Could not issue the run's board capability".into(),
                ));
            }
        }
        let program = match (&self.launchers, Path::new(&launch.argv[0]).file_name()) {
            (Some(dir), Some(name)) => dir.join(name),
            _ => PathBuf::from(&launch.argv[0]),
        };
        let mut cmd = Command::new(program);
        crate::launcher_env::configure_launcher_command(
            &mut cmd,
            &dir,
            &self.launcher_env_path,
            &self.mcp_config_path,
        );
        let spawned = cmd
            .args(&launch.argv[1..])
            .current_dir(&dir)
            .stdin(Stdio::null())
            .stdout(output.try_clone()?)
            .stderr(output)
            .process_group(0)
            .spawn();
        let mut child = match spawned {
            Ok(child) => child,
            Err(_) => {
                self.revoke(&run.id);
                run.status = RunStatus::Failed;
                run.finished_at = Some(now());
                run.error = Some("Could not launch harness".into());
                self.save(&run)?;
                return Err(RunError::Invalid("Could not launch harness".into()));
            }
        };
        let pgid = child.id() as i32;
        run.pgid = Some(pgid);
        if let Err(error) = self.save(&run) {
            // Without its record the run is invisible and never enters
            // `active`, so a harness left running here would be an orphan
            // outside every limit. Stop it before reporting.
            // SAFETY: signalling the process group this call just started.
            unsafe { libc::kill(-pgid, libc::SIGKILL) };
            let _ = child.wait();
            self.revoke(&run.id);
            tracing::warn!(%error, run = %run.id, "could not record a started run; harness stopped");
            return Err(error.into());
        }
        active.insert(
            run.id.clone(),
            Active {
                harness: harness.id(),
                pgid,
            },
        );
        drop(active);
        let timeout = run
            .params
            .get("max_duration_minutes")
            .or_else(|| {
                run.params
                    .get("engagement")
                    .and_then(|engagement| engagement.get("max_duration_minutes"))
            })
            .and_then(Value::as_u64)
            .map(|minutes| Duration::from_secs(minutes.saturating_mul(60)));
        let (finished_tx, finished_rx) = mpsc::channel();
        if let Some(timeout) = timeout {
            let runs = Arc::clone(self);
            let id = run.id.clone();
            std::thread::spawn(move || {
                if finished_rx.recv_timeout(timeout) == Err(mpsc::RecvTimeoutError::Timeout)
                    && let Err(error) = runs.cancel_with_reason(&id, Some("Run time limit reached"))
                {
                    tracing::warn!(?error, run = %id, "could not stop expired live scan");
                }
            });
        }
        let runs = Arc::clone(self);
        let (run_id, harness_id) = (run.id.clone(), run.harness.clone());
        std::thread::spawn(move || {
            let code = match child.wait() {
                Ok(status) => status
                    .code()
                    .unwrap_or_else(|| -status.signal().unwrap_or(1)),
                Err(_) => -1,
            };
            let _ = finished_tx.send(());
            runs.finish(&run_id, &harness_id, code);
        });
        Ok(run)
    }

    fn validate_mantis_resume(&self, id: &str, launch: &Launch) -> Result<(), RunError> {
        let prior = self.get(id)?;
        if prior.harness != "mantis"
            || !matches!(prior.status, RunStatus::Paused | RunStatus::Failed)
            || prior.target != launch.target
            || prior.mode != launch.mode
            || prior.instruction != launch.instruction
        {
            return Err(RunError::Invalid(
                "Resume source does not match this paused review".into(),
            ));
        }
        let path = self.directory(id)?.join("scan.json");
        let bytes = fs::read(path)
            .map_err(|_| RunError::Invalid("Resume source has no scan record".into()))?;
        let scan: Value = serde_json::from_slice(&bytes)
            .map_err(|_| RunError::Invalid("Resume source has an invalid scan record".into()))?;
        if scan.get("exit_code").and_then(Value::as_i64) != Some(2)
            || scan.get("repository") != launch.params.get("repository")
            || scan.get("branch") != launch.params.get("branch")
        {
            return Err(RunError::Invalid(
                "Resume source is not a matching budget pause".into(),
            ));
        }
        Ok(())
    }

    /// A retest replays a finding of finished run `id` against that run's
    /// own target and nothing else ([`crate::tools::retest_target`]).
    fn validate_retest(&self, id: &str, launch: &Launch) -> Result<(), RunError> {
        let source = self
            .get(id)
            .map_err(|_| RunError::Invalid("Unknown retest source run".into()))?;
        if !matches!(source.status, RunStatus::Completed | RunStatus::Findings) {
            return Err(RunError::Invalid(
                "The finding's run has not finished".into(),
            ));
        }
        match crate::tools::retest_target(&source) {
            None => Err(RunError::Invalid(
                "Strix cannot retest findings of this run's target".into(),
            )),
            Some(target) if target != launch.target => Err(RunError::Invalid(format!(
                "A retest must target the finding's run target exactly: {target}"
            ))),
            Some(_) => Ok(()),
        }
    }

    /// Revoke run `id`'s ledger capability and remove its token file.
    fn revoke(&self, id: &str) {
        if let Some(ledger) = self.ledger.get()
            && let Err(error) = ledger.capabilities.revoke_run_file(&ledger.cap_dir, id)
        {
            tracing::warn!(%error, run = id, "could not remove a ledger token file");
        }
    }

    /// Record run `id`'s outcome and free its slot; other runs are untouched.
    fn finish(&self, id: &str, harness: &str, code: i32) {
        // The harness is gone: its capability goes first.
        self.revoke(id);
        let mut ended = None;
        let mut active = self.lock_active();
        if let Ok(mut run) = self.get(id) {
            run.status = if run.status == RunStatus::Cancelling {
                RunStatus::Cancelled
            } else {
                self.harnesses
                    .iter()
                    .find(|h| h.id() == harness)
                    .map_or(RunStatus::Failed, |h| h.outcome(code))
            };
            run.exit_code = Some(code);
            run.finished_at = Some(now());
            run.pgid = None;
            if let Err(error) = self.save(&run) {
                tracing::warn!(%error, run = id, "could not record a finished run");
            }
            ended = Some(run);
        }
        active.remove(id);
        drop(active);
        // The launcher is gone; containers it started may not be.
        self.sweep(id, Some(harness));
        if let (Some(run), Some(ledger)) = (ended, self.ledger.get())
            && run.investigation.is_some()
        {
            (ledger.ended)(run);
        }
    }

    pub fn cancel(self: &Arc<Self>, id: &str) -> Result<Run, RunError> {
        self.cancel_with_reason(id, None)
    }

    fn cancel_with_reason(
        self: &Arc<Self>,
        id: &str,
        reason: Option<&str>,
    ) -> Result<Run, RunError> {
        let active = self.lock_active();
        let mut run = self.get(id)?;
        if let Some(current) = active.get(id)
            && run.status == RunStatus::Running
        {
            run.status = RunStatus::Cancelling;
            if let Some(reason) = reason {
                run.error = Some(reason.to_owned());
            }
            self.save(&run)?;
            let pgid = current.pgid;
            // SAFETY: signalling a process group this service started.
            unsafe { libc::kill(-pgid, libc::SIGTERM) };
            let runs = Arc::clone(self);
            let id = id.to_owned();
            std::thread::spawn(move || {
                std::thread::sleep(KILL_AFTER);
                // Only while this same run is still active: once it has
                // finished, its pgid may belong to another process.
                let active = runs.lock_active();
                if let Some(entry) = active.get(&id).filter(|a| a.pgid == pgid) {
                    let harness = entry.harness;
                    // SAFETY: as above; the group outlived its SIGTERM.
                    unsafe { libc::kill(-pgid, libc::SIGKILL) };
                    drop(active);
                    // A SIGKILLed launcher stops none of its containers.
                    runs.sweep(&id, Some(harness));
                }
            });
        }
        Ok(run)
    }

    /// The latest output, at most [`OUTPUT_TAIL`] bytes.
    pub fn output(&self, id: &str) -> Result<Vec<u8>, RunError> {
        Ok(self.output_since(id, None)?.bytes)
    }

    /// The output from byte `offset` on, so a reader that polls fetches only
    /// what is new. Never more than [`OUTPUT_TAIL`] bytes: a reader further
    /// behind, or one whose offset is past the end (the log was replaced),
    /// gets the tail instead and sees it from `start` differing from the
    /// offset it asked for. `None` is the tail.
    pub fn output_since(&self, id: &str, offset: Option<u64>) -> Result<OutputChunk, RunError> {
        self.get(id)?;
        let mut file = File::open(self.directory(id)?.join("output.log"))?;
        let end = file.seek(SeekFrom::End(0))?;
        let tail = end.saturating_sub(OUTPUT_TAIL);
        let start = match offset {
            Some(offset) if offset <= end => offset.max(tail),
            _ => tail,
        };
        file.seek(SeekFrom::Start(start))?;
        let mut bytes = Vec::new();
        file.take(end - start).read_to_end(&mut bytes)?;
        Ok(OutputChunk {
            start,
            end: start + bytes.len() as u64,
            bytes,
        })
    }

    /// The run's reports, as paths relative to its directory. Symlinks,
    /// hidden harness state and the run record are never listed.
    pub fn files(&self, id: &str) -> Result<Vec<String>, RunError> {
        self.get(id)?;
        let root = self.directory(id)?;
        let mut out = Vec::new();
        walk(&root, &root, &mut out);
        out.sort();
        Ok(out)
    }

    /// A listed report's bytes.
    pub fn file(&self, id: &str, name: &str) -> Result<Vec<u8>, RunError> {
        if !self.files(id)?.iter().any(|f| f == name) {
            return Err(RunError::NotFound);
        }
        let path = self.directory(id)?.join(name);
        if fs::metadata(&path)?.len() > MAX_REPORT {
            return Err(RunError::Invalid(
                "Report exceeds 8 MiB; retrieve it from the workspace".into(),
            ));
        }
        Ok(fs::read(path)?)
    }
}

/// Whether process group `pgid` (still) belongs to the run in `dir`: one of
/// its members, read from `proc`, has `DYSON_TEST_WORKDIR=<dir>` in its
/// environment. A reused pid never does. False where there is no procfs.
fn group_is_run(proc: &Path, pgid: i32, dir: &Path) -> bool {
    let mut marker = b"DYSON_TEST_WORKDIR=".to_vec();
    marker.extend_from_slice(dir.as_os_str().as_encoded_bytes());
    fs::read_dir(proc)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit()))
        })
        .any(|entry| {
            // `pid (comm) state ppid pgrp ...`; comm may hold spaces or `)`.
            let in_group = fs::read_to_string(entry.path().join("stat"))
                .ok()
                .is_some_and(|stat| {
                    stat.rsplit_once(')')
                        .and_then(|(_, rest)| rest.split_whitespace().nth(2)?.parse::<i32>().ok())
                        == Some(pgid)
                });
            in_group
                && fs::read(entry.path().join("environ"))
                    .is_ok_and(|environ| environ.split(|&b| b == 0).any(|var| var == marker))
        })
}

/// Remove (`docker rm -f`) every container matching any of the label
/// filters (`key` or `key=value`). Best effort and bounded: docker may be
/// missing (a laptop) or stuck.
fn sweep_containers(docker: &Path, labels: &[String]) {
    let mut ids = Vec::new();
    for label in labels {
        let Some(out) = bounded(
            Command::new(docker)
                .args(["ps", "-aq", "--no-trunc", "--filter"])
                .arg(format!("label={label}")),
        ) else {
            return;
        };
        ids.extend(
            String::from_utf8_lossy(&out)
                .lines()
                .map(str::trim)
                .filter(|id| {
                    (12..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_hexdigit())
                })
                .map(str::to_owned),
        );
    }
    ids.sort();
    ids.dedup();
    if !ids.is_empty() {
        tracing::info!(
            count = ids.len(),
            ?labels,
            "removing a finished run's containers"
        );
        bounded(Command::new(docker).args(["rm", "-f"]).args(&ids));
    }
}

/// Remove (`docker network rm`) every Docker network matching any of `labels`
/// plus an optional fixed network name. Best effort and bounded.
fn sweep_networks(docker: &Path, labels: &[String], named: Option<&str>) {
    let mut ids = Vec::new();
    for label in labels {
        let Some(out) = bounded(
            Command::new(docker)
                .args(["network", "ls", "-q", "--no-trunc", "--filter"])
                .arg(format!("label={label}")),
        ) else {
            return;
        };
        ids.extend(
            String::from_utf8_lossy(&out)
                .lines()
                .map(str::trim)
                .filter(|id| {
                    (12..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_hexdigit())
                })
                .map(str::to_owned),
        );
    }
    ids.sort();
    ids.dedup();
    if let Some(name) = named {
        ids.push(name.to_owned());
    }
    for net in ids {
        bounded(Command::new(docker).args(["network", "rm", &net]));
    }
}

/// `command`'s stdout if it exits within [`DOCKER_TIMEOUT`] (killed
/// otherwise), else `None`.
fn bounded(command: &mut Command) -> Option<Vec<u8>> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    // Read as it comes, so a long listing cannot fill the pipe and stall.
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut out = Vec::new();
        stdout.read_to_end(&mut out).map(|_| out)
    });
    let started = std::time::Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if started.elapsed() < DOCKER_TIMEOUT => {
                std::thread::sleep(Duration::from_millis(50));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let out = reader.join().ok()?.ok()?;
    status?.success().then_some(out)
}

fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) {
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        let name = entry.file_name();
        if meta.is_dir() {
            if name != ".state" {
                walk(root, &path, out);
            }
        } else if meta.is_file()
            && name != "run.json"
            && path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| REPORT_SUFFIXES.contains(&e))
            && let Ok(relative) = path.strip_prefix(root)
        {
            out.push(relative.to_string_lossy().into_owned());
        }
    }
}

#[cfg(test)]
mod tests;

use super::*;
use crate::tools::Launch;
use serde_json::json;

/// A harness that runs `sh -c <script>` from the request, with its own
/// id and concurrency limit.
struct Fake(&'static str, usize);
impl Harness for Fake {
    fn id(&self) -> &'static str {
        self.0
    }
    fn label(&self) -> &'static str {
        match self.0 {
            "fake" => "Fake",
            "other" => "Other",
            _ => "Wide",
        }
    }
    fn launch(&self, request: &Value) -> Result<Launch, String> {
        Ok(Launch {
            argv: vec![
                "sh".into(),
                "-c".into(),
                request["script"].as_str().unwrap_or("").into(),
            ],
            target: "test".into(),
            mode: "standard".into(),
            instruction: String::new(),
            params: request.get("params").cloned().unwrap_or(Value::Null),
        })
    }
    fn outcome(&self, code: i32) -> RunStatus {
        match code {
            0 => RunStatus::Completed,
            2 => RunStatus::Findings,
            _ => RunStatus::Failed,
        }
    }
    fn max_concurrent(&self) -> usize {
        self.1
    }
}

/// `fake` and `other` take one run each; `wide` takes more than the VM.
fn fakes() -> Vec<Box<dyn Harness>> {
    vec![
        Box::new(Fake("fake", 1)),
        Box::new(Fake("other", 1)),
        Box::new(Fake("wide", MAX_ACTIVE_RUNS + 4)),
    ]
}

fn runs(dir: &Path) -> Arc<Runs> {
    Arc::new(Runs::new(dir, fakes()).unwrap())
}

fn wait_done(runs: &Runs) {
    for _ in 0..500 {
        if runs.active_count() == 0 {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("run did not finish");
}

fn wait_run(runs: &Runs, id: &str) {
    for _ in 0..500 {
        if !runs.get(id).unwrap().active() {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("run {id} did not finish");
}

fn refusal(result: Result<Run, RunError>) -> String {
    match result {
        Err(RunError::Invalid(message)) => message,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[test]
fn a_run_records_output_reports_and_its_outcome() {
    let temp = tempfile::tempdir().unwrap();
    let runs = runs(temp.path());
    let run = runs
        .start(&json!({"harness": "fake", "script": "echo finding; mkdir -p out; echo evidence > out/report.md; exit 2"}), None)
        .unwrap();
    wait_done(&runs);
    let done = runs.get(&run.id).unwrap();
    assert_eq!(
        (done.status, done.exit_code),
        (RunStatus::Findings, Some(2))
    );
    assert_eq!(runs.output(&run.id).unwrap(), b"finding\n");
    assert_eq!(runs.files(&run.id).unwrap(), ["out/report.md"]);
    assert_eq!(runs.file(&run.id, "out/report.md").unwrap(), b"evidence\n");
    assert_eq!(runs.list(Some("fake")).len(), 1);
    assert!(runs.list(Some("strix")).is_empty());
}

#[test]
fn legacy_mantis_budget_pause_can_resume_only_the_same_scope() {
    let temp = tempfile::tempdir().unwrap();
    let runs = runs(temp.path());
    let id = "a".repeat(32);
    fs::create_dir(temp.path().join(&id)).unwrap();
    let prior = Run {
        id: id.clone(),
        harness: "mantis".into(),
        target: "google/mantis@main".into(),
        mode: "auto".into(),
        instruction: "focus".into(),
        params: Value::Null,
        status: RunStatus::Failed,
        started_at: 1.0,
        finished_at: Some(2.0),
        exit_code: Some(1),
        error: None,
        session: None,
        pgid: None,
        user_id: None,
        investigation: None,
        request_event: None,
    };
    runs.save(&prior).unwrap();
    fs::write(
        temp.path().join(&id).join("scan.json"),
        r#"{"exit_code":2,"repository":"https://github.com/google/mantis","branch":"main"}"#,
    )
    .unwrap();
    assert_eq!(runs.get(&id).unwrap().status, RunStatus::Paused);
    assert_eq!(runs.list(Some("mantis"))[0].status, RunStatus::Paused);
    let launch = Launch {
        argv: vec![],
        target: prior.target.clone(),
        mode: prior.mode.clone(),
        instruction: prior.instruction.clone(),
        params: json!({"repository":"https://github.com/google/mantis","branch":"main"}),
    };
    runs.validate_mantis_resume(&id, &launch).unwrap();
    let mut wrong = launch.clone();
    wrong.target = "google/other@main".into();
    assert!(matches!(
        runs.validate_mantis_resume(&id, &wrong),
        Err(RunError::Invalid(_))
    ));
}

#[test]
fn a_retest_must_target_its_finished_source_runs_target() {
    let temp = tempfile::tempdir().unwrap();
    let runs = runs(temp.path());
    let id = "b".repeat(32);
    fs::create_dir(temp.path().join(&id)).unwrap();
    let mut source = Run {
        id: id.clone(),
        harness: "strix".into(),
        target: "https://app.example.test/x".into(),
        mode: "standard".into(),
        instruction: String::new(),
        params: Value::Null,
        status: RunStatus::Findings,
        started_at: 1.0,
        finished_at: Some(2.0),
        exit_code: Some(2),
        error: None,
        session: None,
        pgid: None,
        user_id: None,
        investigation: None,
        request_event: None,
    };
    runs.save(&source).unwrap();
    let launch = |target: &str| Launch {
        argv: vec![],
        target: target.into(),
        mode: "retest".into(),
        instruction: String::new(),
        params: json!({"retest_run": id, "finding": "vuln-0001"}),
    };
    runs.validate_retest(&id, &launch("https://app.example.test/x"))
        .unwrap();
    for target in [
        "https://other.example.test/x",
        "https://app.example.test/y",
        "./app",
    ] {
        assert!(
            matches!(
                runs.validate_retest(&id, &launch(target)),
                Err(RunError::Invalid(_))
            ),
            "{target}"
        );
    }
    assert!(matches!(
        runs.validate_retest(&"c".repeat(32), &launch("https://app.example.test/x")),
        Err(RunError::Invalid(_))
    ));
    for status in [RunStatus::Running, RunStatus::Failed, RunStatus::Cancelled] {
        source.status = status;
        runs.save(&source).unwrap();
        assert!(matches!(
            runs.validate_retest(&id, &launch("https://app.example.test/x")),
            Err(RunError::Invalid(_))
        ));
    }
    // Through `start`: a harness recording `retest_run` gets the check.
    source.status = RunStatus::Completed;
    runs.save(&source).unwrap();
    let refused = runs.start(
        &json!({"harness": "fake", "script": "true", "params": {"retest_run": id}}),
        None,
    );
    assert!(refusal(refused).starts_with("A retest must target"));
}

#[test]
fn one_run_per_harness_cancellation_and_restart_recovery() {
    let temp = tempfile::tempdir().unwrap();
    let runs = runs(temp.path());
    let run = runs
        .start(&json!({"harness": "fake", "script": "sleep 60"}), None)
        .unwrap();
    assert_eq!(
        refusal(runs.start(&json!({"harness": "fake", "script": "true"}), None)),
        "Fake is already running in this VM"
    );
    assert_eq!(runs.cancel(&run.id).unwrap().status, RunStatus::Cancelling);
    wait_done(&runs);
    assert_eq!(runs.get(&run.id).unwrap().status, RunStatus::Cancelled);
    let mut record = runs.get(&run.id).unwrap();
    record.status = RunStatus::Running;
    runs.save(&record).unwrap();
    let restored = Runs::new(temp.path(), fakes()).unwrap();
    assert_eq!(
        restored.get(&run.id).unwrap().status,
        RunStatus::Interrupted
    );
}

#[test]
fn different_harnesses_run_at_once_and_end_independently() {
    let temp = tempfile::tempdir().unwrap();
    let runs = runs(temp.path());
    let slow = runs
        .start(&json!({"harness": "fake", "script": "sleep 60"}), None)
        .unwrap();
    let quick = runs
        .start(
            &json!({"harness": "other", "script": "sleep 0.3; exit 2"}),
            None,
        )
        .unwrap();
    assert_eq!(runs.active_count(), 2);
    assert_eq!((runs.active_for("fake"), runs.active_for("other")), (1, 1));
    // The quick run finishes; the slow one stays active and counted.
    wait_run(&runs, &quick.id);
    assert_eq!(runs.get(&quick.id).unwrap().status, RunStatus::Findings);
    assert_eq!(runs.get(&slow.id).unwrap().status, RunStatus::Running);
    assert_eq!(runs.active_count(), 1);
    // Its slot is free again while the other harness still runs.
    let again = runs
        .start(&json!({"harness": "other", "script": "sleep 60"}), None)
        .unwrap();
    assert_eq!(runs.active_count(), 2);
    // Cancelling one never touches the other.
    runs.cancel(&slow.id).unwrap();
    wait_run(&runs, &slow.id);
    assert_eq!(runs.get(&slow.id).unwrap().status, RunStatus::Cancelled);
    assert_eq!(runs.get(&again.id).unwrap().status, RunStatus::Running);
    assert_eq!(runs.active_for("other"), 1);
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(runs.get(&again.id).unwrap().status, RunStatus::Running);
    runs.cancel(&again.id).unwrap();
    wait_done(&runs);
    assert_eq!(runs.get(&again.id).unwrap().status, RunStatus::Cancelled);
}

#[test]
fn a_harness_may_allow_several_runs_up_to_the_vm_ceiling() {
    let temp = tempfile::tempdir().unwrap();
    let runs = runs(temp.path());
    let first = runs
        .start(&json!({"harness": "fake", "script": "sleep 60"}), None)
        .unwrap();
    let mut wide = Vec::new();
    for _ in 1..MAX_ACTIVE_RUNS {
        wide.push(
            runs.start(&json!({"harness": "wide", "script": "sleep 60"}), None)
                .unwrap(),
        );
    }
    assert_eq!(runs.active_count(), MAX_ACTIVE_RUNS);
    assert_eq!(runs.active_for("wide"), MAX_ACTIVE_RUNS - 1);
    let full = format!("This VM already has {MAX_ACTIVE_RUNS} runs active. Wait for one to finish");
    // Below its own limit, `wide` still meets the VM's.
    assert_eq!(
        refusal(runs.start(&json!({"harness": "wide", "script": "true"}), None)),
        full
    );
    assert_eq!(
        refusal(runs.start(&json!({"harness": "other", "script": "true"}), None)),
        full
    );
    // A harness at its own limit says so first.
    assert_eq!(
        refusal(runs.start(&json!({"harness": "fake", "script": "true"}), None)),
        "Fake is already running in this VM"
    );
    runs.cancel(&first.id).unwrap();
    wait_run(&runs, &first.id);
    assert_eq!(runs.active_count(), MAX_ACTIVE_RUNS - 1);
    let other = runs
        .start(&json!({"harness": "other", "script": "sleep 60"}), None)
        .unwrap();
    for run in wide.iter().chain([&other]) {
        assert_eq!(runs.get(&run.id).unwrap().status, RunStatus::Running);
        runs.cancel(&run.id).unwrap();
    }
    wait_done(&runs);
}

#[test]
fn a_harness_limit_above_one_is_named_in_the_refusal() {
    let temp = tempfile::tempdir().unwrap();
    let runs = Arc::new(Runs::new(temp.path(), vec![Box::new(Fake("wide", 2))]).unwrap());
    let a = runs
        .start(&json!({"harness": "wide", "script": "sleep 60"}), None)
        .unwrap();
    let b = runs
        .start(&json!({"harness": "wide", "script": "sleep 60"}), None)
        .unwrap();
    assert_eq!(
        refusal(runs.start(&json!({"harness": "wide", "script": "true"}), None)),
        "Wide already has 2 runs active in this VM"
    );
    runs.cancel(&a.id).unwrap();
    runs.cancel(&b.id).unwrap();
    wait_done(&runs);
}

#[test]
fn run_deadline_cancels_the_active_process() {
    let temp = tempfile::tempdir().unwrap();
    let runs = runs(temp.path());
    // The fake harness bypasses Strix's 1-minute minimum so the
    // watchdog can be exercised without waiting a minute.
    let run = runs
        .start(&json!({"harness": "fake", "script": "sleep 60", "params": {"engagement": {"max_duration_minutes": 0}}}), None)
        .unwrap();
    wait_done(&runs);
    let done = runs.get(&run.id).unwrap();
    assert_eq!(done.status, RunStatus::Cancelled);
    assert_eq!(done.error.as_deref(), Some("Run time limit reached"));
    let review = runs
        .start(&json!({"harness": "fake", "script": "sleep 60", "params": {"max_duration_minutes": 0}}), None)
        .unwrap();
    wait_done(&runs);
    assert_eq!(runs.get(&review.id).unwrap().status, RunStatus::Cancelled);
}

#[test]
fn reports_never_include_symlinks_hidden_state_or_the_record() {
    let temp = tempfile::tempdir().unwrap();
    let runs = runs(temp.path());
    let run = runs
        .start(&json!({"harness": "fake", "script": "echo x > report.md; mkdir .state; echo s > .state/secrets.json; ln -s /etc/passwd escape.json"}), None)
        .unwrap();
    wait_done(&runs);
    assert_eq!(runs.files(&run.id).unwrap(), ["report.md"]);
    assert!(matches!(
        runs.file(&run.id, "escape.json"),
        Err(RunError::NotFound)
    ));
    assert!(matches!(
        runs.file(&run.id, "../run.json"),
        Err(RunError::NotFound)
    ));
    assert!(matches!(runs.get("../escape"), Err(RunError::NotFound)));
}

#[test]
fn records_written_by_the_python_service_still_load() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("0123456789abcdef0123456789abcdef");
    fs::create_dir(&dir).unwrap();
    fs::write(
        dir.join("run.json"),
        r#"{"id": "0123456789abcdef0123456789abcdef", "harness": "strix", "target": "x", "mode": "quick", "status": "findings", "started_at": 1.5, "finished_at": 2.5, "exit_code": 2}"#,
    )
    .unwrap();
    let runs = runs(temp.path());
    assert_eq!(runs.list(None)[0].status, RunStatus::Findings);
}

#[test]
fn output_since_an_offset_returns_only_the_new_bytes() {
    use std::io::Write as _;
    let temp = tempfile::tempdir().unwrap();
    let id = "0123456789abcdef0123456789abcdef";
    let dir = temp.path().join(id);
    fs::create_dir(&dir).unwrap();
    fs::write(
        dir.join("run.json"),
        format!(r#"{{"id": "{id}", "harness": "strix", "target": "x", "mode": "quick", "status": "findings", "started_at": 1.5}}"#),
    )
    .unwrap();
    fs::write(dir.join("output.log"), b"line one\n").unwrap();
    let runs = runs(temp.path());
    let append = |bytes: &[u8]| {
        fs::OpenOptions::new()
            .append(true)
            .open(dir.join("output.log"))
            .unwrap()
            .write_all(bytes)
            .unwrap();
    };

    let all = runs.output_since(id, None).unwrap();
    assert_eq!(
        (all.start, all.end, &all.bytes[..]),
        (0, 9, &b"line one\n"[..])
    );
    append(b"line two\n");
    let new = runs.output_since(id, Some(all.end)).unwrap();
    assert_eq!(
        (new.start, new.end, &new.bytes[..]),
        (9, 18, &b"line two\n"[..])
    );
    let none = runs.output_since(id, Some(new.end)).unwrap();
    assert_eq!((none.start, none.end, none.bytes.len()), (18, 18, 0));

    // An offset past the end (the log was replaced) starts over from the tail.
    let reset = runs.output_since(id, Some(1000)).unwrap();
    assert_eq!((reset.start, reset.end, reset.bytes.len()), (0, 18, 18));

    // A reader far behind still gets at most the tail, from a later start.
    append(&vec![b'x'; OUTPUT_TAIL as usize + 10]);
    let behind = runs.output_since(id, Some(9)).unwrap();
    assert_eq!(behind.end, 18 + OUTPUT_TAIL + 10);
    assert_eq!(behind.start, behind.end - OUTPUT_TAIL);
    assert_eq!(behind.bytes.len() as u64, OUTPUT_TAIL);
    assert_eq!(runs.output(id).unwrap(), behind.bytes);
}

#[test]
fn an_unknown_status_is_an_error_not_a_default() {
    let temp = tempfile::tempdir().unwrap();
    let id = "0123456789abcdef0123456789abcdef";
    let dir = temp.path().join(id);
    fs::create_dir(&dir).unwrap();
    fs::write(
        dir.join("run.json"),
        format!(r#"{{"id": "{id}", "harness": "strix", "target": "x", "mode": "quick", "status": "exploded", "started_at": 1.5}}"#),
    )
    .unwrap();
    let runs = runs(temp.path());
    assert!(matches!(runs.get(id), Err(RunError::Io(_))));
    assert!(runs.list(None).is_empty());
}

/// A fake `docker` that logs its arguments and lists one container.
fn fake_host(dir: &Path) -> (Host, PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let log = dir.join("docker.log");
    let docker = dir.join("docker");
    fs::write(
        &docker,
        format!(
            "#!/bin/sh\necho \"$*\" >> '{}'\n[ \"$1\" = ps ] && echo 0123456789ab0123456789ab\nexit 0\n",
            log.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&docker, fs::Permissions::from_mode(0o755)).unwrap();
    fs::create_dir(dir.join("proc")).unwrap();
    let host = Host {
        docker,
        proc: dir.join("proc"),
    };
    (host, log)
}

fn wait_log(log: &Path, wanted: &[String]) {
    for _ in 0..500 {
        let text = fs::read_to_string(log).unwrap_or_default();
        if wanted.iter().all(|w| text.lines().any(|line| line == w)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!(
        "docker was not called with {wanted:?}: {}",
        fs::read_to_string(log).unwrap_or_default()
    );
}

#[test]
fn containers_of_ended_runs_and_leftovers_at_startup_are_removed() {
    let temp = tempfile::tempdir().unwrap();
    let (host, log) = fake_host(temp.path());
    let root = temp.path().join("runs");
    let runs = Arc::new(Runs::open(root, fakes(), host.clone()).unwrap());
    let ps = |label: &str| format!("ps -aq --no-trunc --filter label={label}");
    let removed = "rm -f 0123456789ab0123456789ab".to_owned();
    // At startup no run is active: anything labelled (including OpenHack
    // pentest containers and networks) is left over.
    wait_log(
        &log,
        &[
            ps("glitch.run"),
            ps("strix-run-id"),
            ps("ph4.job"),
            ps("openhack.pentest"),
            removed.clone(),
            "network ls -q --no-trunc --filter label=ph4.job".to_owned(),
            "network rm openhack-runner".to_owned(),
        ],
    );
    fs::remove_file(&log).unwrap();
    let done = runs
        .start(&json!({"harness": "fake", "script": "exit 0"}), None)
        .unwrap();
    wait_done(&runs);
    wait_log(
        &log,
        &[
            ps(&format!("glitch.run={}", done.id)),
            ps(&format!("strix-run-id={}", done.id)),
            removed.clone(),
        ],
    );
    let cancelled = runs
        .start(&json!({"harness": "fake", "script": "sleep 60"}), None)
        .unwrap();
    runs.cancel(&cancelled.id).unwrap();
    wait_done(&runs);
    wait_log(&log, &[ps(&format!("glitch.run={}", cancelled.id))]);

    // When an `openhack` run ends, its `ph4.job` containers and pentest
    // networks are swept too.
    fs::remove_file(&log).unwrap();
    let mut with_openhack = fakes();
    with_openhack.push(Box::new(Fake("openhack", 1)));
    let oh_runs = Arc::new(Runs::open(temp.path().join("oh-runs"), with_openhack, host).unwrap());
    wait_log(&log, &["network rm openhack-runner".to_owned()]);
    fs::remove_file(&log).unwrap();
    let oh = oh_runs
        .start(&json!({"harness": "openhack", "script": "exit 0"}), None)
        .unwrap();
    wait_done(&oh_runs);
    wait_log(
        &log,
        &[
            ps(&format!("glitch.run={}", oh.id)),
            ps("ph4.job"),
            ps("openhack.pentest"),
            "network ls -q --no-trunc --filter label=ph4.job".to_owned(),
            "network rm openhack-runner".to_owned(),
        ],
    );
}

#[test]
fn the_process_group_is_recorded_while_the_run_is_active() {
    let temp = tempfile::tempdir().unwrap();
    let runs = runs(temp.path());
    let run = runs
        .start(&json!({"harness": "fake", "script": "sleep 60"}), None)
        .unwrap();
    let pgid = runs.get(&run.id).unwrap().pgid.expect("recorded");
    assert!(pgid > 1);
    runs.cancel(&run.id).unwrap();
    wait_done(&runs);
    assert_eq!(runs.get(&run.id).unwrap().pgid, None);
}

/// A Glitch restart finds a run still marked running with its process
/// group: it is killed only while one of its members carries the run's
/// working directory (a reused pid never does).
#[test]
fn a_restart_kills_the_recorded_group_only_if_it_is_still_the_runs() {
    let temp = tempfile::tempdir().unwrap();
    let (host, _log) = fake_host(temp.path());
    let root = temp.path().join("runs");
    let id = "d".repeat(32);
    fs::create_dir_all(root.join(&id)).unwrap();
    let mut child = Command::new("sleep")
        .arg("30")
        .process_group(0)
        .spawn()
        .unwrap();
    let pid = child.id() as i32;
    let record = Run {
        id: id.clone(),
        harness: "fake".into(),
        target: "test".into(),
        mode: "standard".into(),
        instruction: String::new(),
        params: Value::Null,
        status: RunStatus::Running,
        started_at: 1.0,
        finished_at: None,
        exit_code: None,
        error: None,
        session: None,
        pgid: Some(pid),
        user_id: None,
        investigation: None,
        request_event: None,
    };
    let proc_entry = host.proc.join(pid.to_string());
    fs::create_dir(&proc_entry).unwrap();
    // A name with spaces and a parenthesis must not shift the fields.
    fs::write(
        proc_entry.join("stat"),
        format!("{pid} (we ird) x) S 1 {pid} {pid} 0 -1 4194304"),
    )
    .unwrap();
    let environ = |dir: &Path| {
        let mut bytes = b"PATH=/usr/bin\0DYSON_TEST_WORKDIR=".to_vec();
        bytes.extend_from_slice(dir.as_os_str().as_encoded_bytes());
        bytes.push(0);
        bytes
    };
    let opened =
        |runs_root: &Path| Runs::open(runs_root.to_path_buf(), fakes(), host.clone()).unwrap();
    // Another run's directory: the pid was reused, leave it alone.
    fs::write(
        proc_entry.join("environ"),
        environ(&root.join("e".repeat(32))),
    )
    .unwrap();
    opened(&root).save(&record).unwrap();
    let restarted = opened(&root);
    let interrupted = restarted.get(&id).unwrap();
    assert_eq!(
        (interrupted.status, interrupted.pgid),
        (RunStatus::Interrupted, None)
    );
    std::thread::sleep(Duration::from_millis(200));
    assert!(
        child.try_wait().unwrap().is_none(),
        "an unrelated group was killed"
    );
    // The run's own group: killed.
    fs::write(proc_entry.join("environ"), environ(&root.join(&id))).unwrap();
    restarted.save(&record).unwrap();
    opened(&root);
    let status = child.wait().unwrap();
    assert_eq!(status.signal(), Some(libc::SIGKILL));
    assert!(!group_is_run(&host.proc, pid, &root.join("f".repeat(32))));
}

/// The record cannot be written after the harness started: the
/// harness must be stopped (not left running untracked) and the VM
/// must still take a new run.
#[test]
fn a_failed_record_after_spawn_stops_the_harness_and_frees_the_slot() {
    let temp = tempfile::tempdir().unwrap();
    let runs = runs(temp.path());
    let marker = temp.path().join("harness-alive");
    let script = format!(
        "while true; do touch {}; sleep 0.05; done",
        marker.display()
    );
    runs.fail_next_save
        .store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(matches!(
        runs.start(&json!({"harness": "fake", "script": script}), None),
        Err(RunError::Io(_))
    ));
    std::thread::sleep(Duration::from_millis(200));
    let _ = fs::remove_file(&marker);
    std::thread::sleep(Duration::from_millis(300));
    assert!(!marker.exists(), "the harness is still running untracked");
    assert_eq!(runs.active_count(), 0);
}

#[test]
fn launcher_children_get_explicit_env_and_never_inherit_dyson_secrets() {
    let temp = tempfile::tempdir().unwrap();
    let env_file = temp.path().join("launcher.env");
    let mcp_file = temp.path().join("mcp-servers.json");
    let runs = Arc::new(
        Runs::new(temp.path(), fakes())
            .unwrap()
            .with_launcher_files(&env_file, &mcp_file),
    );
    // Run `env` inside the spawned launcher child.
    let run = runs
        .start(&json!({"harness": "fake", "script": "env"}), None)
        .unwrap();
    wait_done(&runs);
    let out = String::from_utf8(runs.output(&run.id).unwrap()).unwrap();
    assert!(
        out.lines()
            .any(|l| l == format!("DYSON_LAUNCHER_ENV={}", env_file.display())),
        "missing DYSON_LAUNCHER_ENV: {out}"
    );
    assert!(
        out.lines()
            .any(|l| l == format!("DYSON_MCP_CONFIG={}", mcp_file.display())),
        "missing DYSON_MCP_CONFIG: {out}"
    );
    assert!(
        out.lines()
            .any(|l| l == format!("DYSON_TEST_WORKDIR={}", temp.path().join(&run.id).display())),
        "missing DYSON_TEST_WORKDIR: {out}"
    );
    for secret_prefix in [
        "SWARM_BEARER_TOKEN=",
        "SWARM_PROXY_TOKEN=",
        "SWARM_STATE_SYNC_TOKEN=",
        "SWARM_INGEST_TOKEN=",
        "X_SWARM_CONFIGURE=",
    ] {
        assert!(
            !out.lines().any(|l| l.starts_with(secret_prefix)),
            "child inherited secret {secret_prefix}: {out}"
        );
    }
}

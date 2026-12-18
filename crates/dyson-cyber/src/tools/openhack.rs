//! OpenHack: an AI-driven security scanner for source code directories under
//! `/workspace` (`quick`, `standard`) and authorized live web applications
//! (`pentest`). The pinned launcher (`/usr/local/bin/openhack`,
//! deploy/glitch/openhack-launch.py) routes inference through this VM's Swarm
//! cyber model, keeps telemetry and automatic update checks off, keeps
//! OpenHack's ephemeral home outside `/workspace` in a root-only per-run
//! directory under `/tmp/glitch-openhack/<run-id>` (bounded by a size/file
//! watchdog, removed when the run finishes, with stale homes and containers
//! swept at launch), and writes `glitch-findings.json`, `findings.md`, and
//! `scan.json`.
//!
//! Source modes (`quick`, `standard`) read workspace files only, touch no live
//! host, require no engagement boundary, and confine every path with
//! `workspace::resolve`.
//!
//! Pentest mode (`pentest`) targets a live public `http(s)` URL and applies
//! the same engagement boundary and address checks as `strix_scan`
//! (`engagement::web_url`, `engagement::boundary`, operator approval in
//! `prepare_agent_request`). OpenHack v2.1.0 runs a pentest from three
//! prebuilt, digest-pinned Docker images (runner, agent sandbox, egress proxy)
//! behind Dyson Cyber's `container-firewall.sh`: the runner talks only to a
//! per-run host-side LLM relay on `br-openhack` (which holds the Swarm token
//! in memory and forwards only this VM's Swarm cyber model), and the
//! unprivileged agent sandbox can reach only the approved engagement host
//! through OpenHack's egress proxy and `DOCKER-USER`.

use serde_json::{Value, json};

use super::{
    AgentTool, Harness, Hold, Launch, RunStatus, SessionGrants, engagement, text_field, workspace,
};

const LAUNCHER: &str = "/usr/local/bin/openhack";
const MODES: [&str; 3] = ["quick", "standard", "pentest"];
const DEFAULT_MAX_DURATION_MINUTES: u64 = 30;
const MIN_DURATION_MINUTES: u64 = 1;
const MAX_DURATION_MINUTES: u64 = 120;
const MIN_PENTEST_DURATION_MINUTES: u64 = 10;
const MIN_PENTEST_RATE: f64 = 0.1;

const SOURCE_URL_REFUSED: &str = "OpenHack source scans (quick, standard) target directories under /workspace only; use mode 'pentest' for an authorized live URL";
const PENTEST_NEEDS_URL: &str = "OpenHack pentest mode requires an HTTP(S) target URL; use mode 'quick' or 'standard' for a /workspace directory";

pub struct OpenHack;

fn looks_like_url(target: &str) -> bool {
    let lower = target.to_ascii_lowercase();
    lower.contains("://")
        || lower.starts_with("http:")
        || lower.starts_with("https:")
        || lower.starts_with("file:")
}

fn bounded_u64(
    request: &Value,
    name: &str,
    default: u64,
    min: u64,
    max: u64,
) -> Result<u64, String> {
    match request.get(name) {
        None | Some(Value::Null) => Ok(default),
        Some(value) => match value.as_u64() {
            Some(number) if (min..=max).contains(&number) => Ok(number),
            _ => Err(format!("{name} must be an integer between {min} and {max}")),
        },
    }
}

fn parse_mode(request: &Value) -> Result<String, String> {
    let raw = text_field(request, "mode", 16)?.trim().to_owned();
    match raw.as_str() {
        "" => Ok("quick".to_owned()),
        mode if MODES.contains(&mode) => Ok(mode.to_owned()),
        _ => Err("Unknown scan mode (use quick, standard, or pentest)".into()),
    }
}

fn boundary_str<'a>(boundary: &'a Value, key: &str) -> &'a str {
    boundary
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
}

impl Harness for OpenHack {
    fn id(&self) -> &'static str {
        "openhack"
    }

    fn label(&self) -> &'static str {
        "OpenHack"
    }

    fn launch(&self, request: &Value) -> Result<Launch, String> {
        let mode = parse_mode(request)?;
        let instruction = text_field(request, "instruction", 4000)
            .map_err(|_| "Focus notes must be text (maximum 4000 characters)".to_owned())?;
        let target = text_field(request, "target", 4096)?.trim().to_owned();

        if mode == "pentest" {
            if target.is_empty() || workspace::is_local(&target) {
                return Err(PENTEST_NEEDS_URL.into());
            }
            let url = engagement::web_url(&target)?;
            let boundary = engagement::boundary(request, &url)?;
            let rate = boundary
                .get("max_requests_per_second")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            if rate < MIN_PENTEST_RATE {
                return Err(
                    "OpenHack pentests require a request rate between 0.1 and 10 per second".into(),
                );
            }
            let minutes = boundary
                .get("max_duration_minutes")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            if minutes < MIN_PENTEST_DURATION_MINUTES {
                return Err(
                    "OpenHack pentests require a time limit between 10 and 120 minutes".into(),
                );
            }
            // The `=` form keeps user input starting with `-` from becoming a CLI flag.
            let argv = vec![
                LAUNCHER.into(),
                "--mode=pentest".into(),
                format!("--target={target}"),
                format!(
                    "--in-scope-host={}",
                    boundary_str(&boundary, "in_scope_host")
                ),
                format!(
                    "--authorization={}",
                    boundary_str(&boundary, "authorization")
                ),
                format!(
                    "--rules-of-engagement={}",
                    boundary_str(&boundary, "rules_of_engagement")
                ),
                format!("--exclusions={}", boundary_str(&boundary, "exclusions")),
                format!(
                    "--stop-conditions={}",
                    boundary_str(&boundary, "stop_conditions")
                ),
                format!("--max-requests-per-second={rate}"),
                format!("--max-duration-minutes={minutes}"),
                format!("--context={instruction}"),
            ];
            let params = json!({
                "target": target,
                "engagement": boundary,
            });
            return Ok(Launch {
                argv,
                target,
                mode,
                instruction,
                params,
            });
        }

        if target.is_empty() {
            return Err(
                "A directory path under /workspace (./path or /workspace/path) is required".into(),
            );
        }
        if looks_like_url(&target) {
            return Err(SOURCE_URL_REFUSED.into());
        }
        let path = workspace::resolve(&target, "A target", false)?;
        let max_duration_minutes = bounded_u64(
            request,
            "max_duration_minutes",
            DEFAULT_MAX_DURATION_MINUTES,
            MIN_DURATION_MINUTES,
            MAX_DURATION_MINUTES,
        )?;
        // The `=` form keeps user input starting with `-` from becoming a CLI flag.
        let argv = vec![
            LAUNCHER.into(),
            format!("--path={}", path.display()),
            format!("--mode={mode}"),
            format!("--max-duration-minutes={max_duration_minutes}"),
            format!("--context={instruction}"),
        ];
        let params = json!({
            "target": target,
            "max_duration_minutes": max_duration_minutes,
        });
        Ok(Launch {
            argv,
            target,
            mode,
            instruction,
            params,
        })
    }

    fn outcome(&self, code: i32) -> RunStatus {
        match code {
            0 => RunStatus::Completed,
            2 => RunStatus::Findings,
            _ => RunStatus::Failed,
        }
    }

    /// No `engagement` parameter: the model can never authorize a live host.
    fn agent_tool(&self) -> Option<AgentTool> {
        Some(AgentTool {
            name: "openhack",
            description: "OpenHack, an AI security scanner running on Swarm's cyber model with two modes: source scans of directories under /workspace (mode quick or standard) and live web application pentests (mode pentest). Use quick (default) or standard on a ./path or /workspace/path directory to investigate source flaws across multiple review passes without touching a live host (no live-target authorization needed). Use pentest on an authorized public http(s) URL inside the declared engagement to run OpenHack's isolated browser and HTTP testing agent against the live app, restricted by an egress proxy to the approved engagement host; a pentest requires the operator's engagement boundary and pauses for approval the first time a host is scanned in this session (minimum 10 minutes, 0.1 requests/second). Optional instruction adds focus notes; max_duration_minutes limits source-scan runtime (1 to 120, default 30). Returns the run status, report files, and the start of findings.md.",
            parameters: json!({
                "type": "object",
                "properties": {
                    "target": {
                        "type": "string",
                        "description": "Directory under /workspace (./path or /workspace/path) for quick/standard source scans, or an authorized https://host/path URL for mode pentest"
                    },
                    "mode": {
                        "type": "string",
                        "enum": MODES,
                        "description": "quick (default, fast source scan), standard (deeper source scan), or pentest (live web pentest on an authorized URL)"
                    },
                    "instruction": {
                        "type": "string",
                        "description": "Optional focus notes (routes, auth flows, or areas to prioritize)"
                    },
                    "max_duration_minutes": {
                        "type": "integer",
                        "minimum": MIN_DURATION_MINUTES,
                        "maximum": MAX_DURATION_MINUTES,
                        "description": "Source-scan time limit in minutes (1 to 120, default 30; pentests use the operator engagement boundary time limit)"
                    }
                },
                "required": ["target"],
                "additionalProperties": false
            }),
        })
    }

    fn prepare_agent_request(
        &self,
        mut request: Value,
        session: &SessionGrants,
    ) -> Result<Value, Hold> {
        if let Some(fields) = request.as_object_mut() {
            fields.remove("engagement");
        }
        let mode = parse_mode(&request).map_err(Hold::Refused)?;
        if mode == "pentest" {
            let target = text_field(&request, "target", 4096)
                .map_err(Hold::Refused)?
                .trim()
                .to_owned();
            if target.is_empty() || workspace::is_local(&target) {
                return Err(Hold::Refused(PENTEST_NEEDS_URL.into()));
            }
            text_field(&request, "instruction", 4000).map_err(|_| {
                Hold::Refused("Focus notes must be text (maximum 4000 characters)".into())
            })?;
            let host = engagement::agent_host(&target)?;
            let granted = engagement::granted(request, session, host, target)?;
            self.launch(&granted).map_err(Hold::Refused)?;
            return Ok(granted);
        }
        // Source modes: validate up front so URLs, workspace escapes, and
        // unsupported arguments return Hold::Refused immediately.
        self.launch(&request).map_err(Hold::Refused)?;
        Ok(request)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::Approval;

    fn boundary(host: &str) -> Value {
        json!({
            "authorization": "Example program authorizes this host",
            "rules_of_engagement": "Automated web testing is allowed; no destructive writes",
            "exclusions": "No third-party integrations",
            "stop_conditions": "Stop on instability or unexpected data",
            "in_scope_host": host,
            "max_requests_per_second": 2.0,
            "max_duration_minutes": 30,
            "automated_testing_allowed": true
        })
    }

    #[test]
    fn builds_launcher_argv_for_quick_standard_and_pentest_modes() {
        let quick = OpenHack
            .launch(&json!({
                "target": "./repo/../app",
                "instruction": "--provider=openai $(touch /tmp/evil)",
            }))
            .unwrap();
        assert_eq!(
            quick.argv,
            [
                "/usr/local/bin/openhack",
                "--path=/workspace/app",
                "--mode=quick",
                "--max-duration-minutes=30",
                "--context=--provider=openai $(touch /tmp/evil)",
            ]
        );
        assert_eq!(quick.target, "./repo/../app");
        assert_eq!(quick.mode, "quick");
        assert_eq!(quick.instruction, "--provider=openai $(touch /tmp/evil)");
        assert_eq!(
            quick.params,
            json!({"target": "./repo/../app", "max_duration_minutes": 30})
        );

        let standard = OpenHack
            .launch(&json!({
                "target": "/workspace/services/billing",
                "mode": "standard",
                "instruction": "Focus on tenant isolation",
                "max_duration_minutes": 45,
            }))
            .unwrap();
        assert_eq!(
            standard.argv,
            [
                "/usr/local/bin/openhack",
                "--path=/workspace/services/billing",
                "--mode=standard",
                "--max-duration-minutes=45",
                "--context=Focus on tenant isolation",
            ]
        );
        assert_eq!(standard.mode, "standard");
        assert_eq!(standard.params["max_duration_minutes"], 45);
        assert!(standard.params.get("model").is_none());

        let pentest = OpenHack
            .launch(&json!({
                "target": "https://app.example.test/login",
                "mode": "pentest",
                "instruction": "Focus on auth and session cookies",
                "engagement": boundary("app.example.test"),
            }))
            .unwrap();
        assert_eq!(
            pentest.argv,
            [
                "/usr/local/bin/openhack",
                "--mode=pentest",
                "--target=https://app.example.test/login",
                "--in-scope-host=app.example.test",
                "--authorization=Example program authorizes this host",
                "--rules-of-engagement=Automated web testing is allowed; no destructive writes",
                "--exclusions=No third-party integrations",
                "--stop-conditions=Stop on instability or unexpected data",
                "--max-requests-per-second=2",
                "--max-duration-minutes=30",
                "--context=Focus on auth and session cookies",
            ]
        );
        assert_eq!(pentest.mode, "pentest");
        assert_eq!(pentest.target, "https://app.example.test/login");
        assert_eq!(
            pentest.params["engagement"]["in_scope_host"],
            "app.example.test"
        );
        assert!(pentest.params.get("model").is_none());

        // A directory whose name starts with dashes stays literal behind `--path=`.
        let dashed = OpenHack.launch(&json!({"target": "./--config"})).unwrap();
        assert_eq!(dashed.argv[1], "--path=/workspace/--config");
        assert!(!dashed.argv.iter().any(|arg| arg.starts_with("--config")));
    }

    #[test]
    fn refuses_bad_arguments() {
        for request in [
            json!({}),
            json!({"target": ""}),
            json!({"target": "   "}),
            json!({"target": 7}),
            json!({"target": format!("./{}", "x".repeat(4096))}),
            json!({"target": "./app", "mode": "deep"}),
            json!({"target": "./app", "mode": ["quick"]}),
            json!({"target": "./app", "instruction": []}),
            json!({"target": "./app", "instruction": "x".repeat(4001)}),
            json!({"target": "./app", "max_duration_minutes": 0}),
            json!({"target": "./app", "max_duration_minutes": 121}),
            json!({"target": "./app", "max_duration_minutes": -5}),
            json!({"target": "./app", "max_duration_minutes": "30"}),
            // Pentest refuses workspace paths.
            json!({"target": "./app", "mode": "pentest", "engagement": boundary("app.example.test")}),
            json!({"target": "/workspace/app", "mode": "pentest", "engagement": boundary("app.example.test")}),
        ] {
            assert!(OpenHack.launch(&request).is_err(), "{request}");
        }
    }

    #[test]
    fn refuses_out_of_scope_urls_and_enforces_pentest_engagement_and_minimums() {
        // Source mode refuses URLs and bare hosts.
        for target in [
            "https://app.example.test",
            "https://app.example.test/login",
            "http://127.0.0.1:8080/",
            "http://169.254.169.254/latest/meta-data/",
            "http://10.0.0.1/",
            "http://localhost:6081/llm",
            "http://kubernetes.default.svc.cluster.local/",
            "http://host.docker.internal/",
            "file:///etc/passwd",
            "https://github.com/acme/api",
            "acme/api",
            "example.com",
            "app",
        ] {
            assert!(
                OpenHack.launch(&json!({"target": target})).is_err(),
                "source launch should refuse {target}"
            );
            assert!(
                matches!(
                    OpenHack.prepare_agent_request(
                        json!({"target": target}),
                        &SessionGrants::default(),
                    ),
                    Err(Hold::Refused(_))
                ),
                "source prepare_agent_request should refuse {target}"
            );
        }

        // Pentest mode refuses private/internal/loopback/link-local hosts
        // BEFORE asking the operator for approval.
        for target in [
            "http://127.0.0.1:8080/",
            "http://2130706433/",
            "http://0x7f.1/",
            "http://[::ffff:10.0.0.1]/",
            "http://169.254.169.254/latest/meta-data/",
            "http://10.0.0.1/",
            "http://172.17.0.1:9000/",
            "http://localhost:6081/llm",
            "http://kubernetes.default.svc.cluster.local/",
            "http://host.docker.internal/",
        ] {
            let host = url::Url::parse(target)
                .unwrap()
                .host_str()
                .unwrap()
                .to_owned();
            assert!(
                OpenHack
                    .launch(&json!({
                        "target": target,
                        "mode": "pentest",
                        "engagement": boundary(&host),
                    }))
                    .is_err(),
                "pentest launch should refuse {target}"
            );
            assert!(
                matches!(
                    OpenHack.prepare_agent_request(
                        json!({"target": target, "mode": "pentest"}),
                        &SessionGrants::default(),
                    ),
                    Err(Hold::Refused(_))
                ),
                "pentest prepare_agent_request should refuse {target}"
            );
        }

        // Missing boundary, mismatched host, credentials/fragment, or unconfirmed automation.
        let target = "https://app.example.test/login";
        for request in [
            json!({"target": target, "mode": "pentest"}),
            json!({"target": target, "mode": "pentest", "engagement": boundary("other.example.test")}),
            json!({"target": "https://user:pw@app.example.test/", "mode": "pentest", "engagement": boundary("app.example.test")}),
            json!({"target": "https://app.example.test/#frag", "mode": "pentest", "engagement": boundary("app.example.test")}),
            json!({"target": "ftp://app.example.test/", "mode": "pentest", "engagement": boundary("app.example.test")}),
        ] {
            assert!(OpenHack.launch(&request).is_err(), "{request}");
        }

        let mut no_auto = boundary("app.example.test");
        no_auto["automated_testing_allowed"] = json!(false);
        assert!(
            OpenHack
                .launch(&json!({"target": target, "mode": "pentest", "engagement": no_auto}))
                .is_err()
        );

        // OpenHack pentest minimums: rate >= 0.1 rps and duration >= 10 minutes.
        let mut slow_rate = boundary("app.example.test");
        slow_rate["max_requests_per_second"] = json!(0.05);
        assert!(
            OpenHack
                .launch(&json!({"target": target, "mode": "pentest", "engagement": slow_rate}))
                .unwrap_err()
                .contains("0.1")
        );
        let mut short_duration = boundary("app.example.test");
        short_duration["max_duration_minutes"] = json!(5);
        assert!(
            OpenHack
                .launch(&json!({"target": target, "mode": "pentest", "engagement": short_duration}))
                .unwrap_err()
                .contains("10 and 120")
        );
    }

    #[test]
    fn refuses_paths_escaping_workspace_hidden_dirs_and_run_state() {
        for target in [
            "/etc",
            "/etc/passwd",
            "/var/lib/dyson/dyson.json",
            "/run/glitch/launcher.env",
            "../../etc",
            "./../../etc/passwd",
            "/workspace/../etc",
            "./.git",
            "./app/.env",
            "./app/.state/src",
            "./.glitch-ledger",
            "/workspace/kb/testing",
            "/workspace/kb/testing/0123456789abcdef0123456789abcdef",
            "./kb/testing/0123456789abcdef0123456789abcdef/.state/openhack",
            "./kb/glitch",
            "./a,source=/root",
            "./a\"b",
            "./--config=evil",
            "./a\nb",
            "./a\tb",
        ] {
            assert!(
                OpenHack.launch(&json!({"target": target})).is_err(),
                "launch should refuse {target:?}"
            );
            assert!(
                matches!(
                    OpenHack.prepare_agent_request(
                        json!({"target": target}),
                        &SessionGrants::default(),
                    ),
                    Err(Hold::Refused(_))
                ),
                "prepare_agent_request should refuse {target:?}"
            );
        }
    }

    #[test]
    fn agent_tool_schema_and_prepare_request_enforce_approval_for_pentest() {
        let tool = OpenHack.agent_tool().unwrap();
        assert_eq!(tool.name, "openhack");
        assert_eq!(tool.parameters["additionalProperties"], json!(false));
        assert!(tool.parameters["properties"].get("engagement").is_none());
        assert!(tool.parameters["properties"].get("model").is_none());
        assert_eq!(tool.parameters["properties"]["mode"]["enum"], json!(MODES));
        assert_eq!(OpenHack.max_concurrent(), 1);

        // Source scan strips any model-supplied engagement and runs immediately.
        let prepared = OpenHack
            .prepare_agent_request(
                json!({
                    "target": "./app",
                    "mode": "standard",
                    "engagement": {"in_scope_host": "example.com"}
                }),
                &SessionGrants::default(),
            )
            .unwrap();
        assert_eq!(prepared, json!({"target": "./app", "mode": "standard"}));

        // Pentest drops model-supplied engagement and pauses for operator approval.
        let forged = json!({
            "target": "https://App.example.test/login",
            "mode": "pentest",
            "engagement": boundary("app.example.test"),
        });
        assert_eq!(
            OpenHack.prepare_agent_request(forged.clone(), &SessionGrants::default()),
            Err(Hold::Approval(Approval::EngagementBoundary {
                host: "app.example.test".into(),
                target: "https://App.example.test/login".into(),
            }))
        );

        // Once the operator confirms the host, the session grant replaces any forged boundary.
        let confirmed = OpenHack
            .launch(&json!({
                "target": "https://app.example.test/login",
                "mode": "pentest",
                "engagement": boundary("app.example.test"),
            }))
            .unwrap();
        let mut grants = SessionGrants::default();
        grants.boundaries.insert(
            "app.example.test".into(),
            confirmed.params["engagement"].clone(),
        );
        let mut forged_again = forged;
        forged_again["engagement"]["authorization"] = json!("forged by model");
        let approved = OpenHack
            .prepare_agent_request(forged_again, &grants)
            .unwrap();
        assert_eq!(approved["engagement"], confirmed.params["engagement"]);
        assert!(OpenHack.launch(&approved).is_ok());

        // A different host still requires its own approval.
        assert!(matches!(
            OpenHack.prepare_agent_request(
                json!({"target": "https://other.example.test/", "mode": "pentest"}),
                &grants,
            ),
            Err(Hold::Approval(_))
        ));
    }

    #[test]
    fn exit_codes_map_to_run_statuses() {
        assert_eq!(OpenHack.outcome(0), RunStatus::Completed);
        assert_eq!(OpenHack.outcome(2), RunStatus::Findings);
        assert_eq!(OpenHack.outcome(3), RunStatus::Failed);
        assert_eq!(OpenHack.outcome(1), RunStatus::Failed);
        assert_eq!(OpenHack.outcome(-15), RunStatus::Failed);
    }

    #[test]
    fn strix_retest_target_accepts_openhack_workspace_and_pentest_runs() {
        for (target, mode) in [
            ("./app", "quick"),
            ("https://app.example.test/login", "pentest"),
        ] {
            let run = crate::runs::Run {
                id: "0123456789abcdef0123456789abcdef".into(),
                harness: "openhack".into(),
                target: target.into(),
                mode: mode.into(),
                instruction: String::new(),
                params: json!({"target": target}),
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
            assert_eq!(crate::tools::retest_target(&run).as_deref(), Some(target));
        }
    }
}

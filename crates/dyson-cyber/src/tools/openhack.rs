//! OpenHack: an AI-driven source code security scanner for directories under
//! `/workspace`. The pinned launcher (`/usr/local/bin/openhack`,
//! deploy/glitch/openhack-launch.py) configures OpenHack's custom
//! OpenAI-compatible provider against this VM's Swarm cyber inference route,
//! keeps telemetry and automatic update checks off, keeps OpenHack's ephemeral
//! home (and temporary Swarm proxy token) outside `/workspace` in a root-only
//! per-run directory under `/tmp/glitch-openhack/<run-id>` (bounded by a
//! size/file watchdog, removed when the run finishes, with stale homes swept
//! at launch), and writes `glitch-findings.json`, `findings.md`, and
//! `scan.json`.
//!
//! Only local workspace source scans are exposed here. OpenHack v2.1.0's
//! pentest harness runs a Docker runner container with `/var/run/docker.sock`
//! mounted and `host.docker.internal` callbacks (plus runtime `docker build`
//! of unpinned pentest images), which cannot operate behind Dyson Cyber's
//! `container-firewall.sh` without weakening host isolation or modifying
//! OpenHack. Any URL or `pentest` mode request is therefore refused; use
//! `strix_scan` for authorized live web targets.
//!
//! Reading workspace source touches no live host, so no engagement boundary is
//! required, and every path is strictly confined by `workspace::resolve`.

use serde_json::{Value, json};

use super::{AgentTool, Harness, Hold, Launch, RunStatus, SessionGrants, text_field, workspace};

const LAUNCHER: &str = "/usr/local/bin/openhack";
const MODES: [&str; 2] = ["quick", "standard"];
const DEFAULT_MAX_DURATION_MINUTES: u64 = 30;
const MIN_DURATION_MINUTES: u64 = 1;
const MAX_DURATION_MINUTES: u64 = 120;

const URL_REFUSED: &str = "OpenHack in Dyson Cyber scans directories under /workspace only; URL pentests are disabled (use strix_scan for authorized live URLs)";
const PENTEST_REFUSED: &str = "OpenHack pentest mode is not enabled in Dyson Cyber; use mode 'quick' or 'standard' on a /workspace directory (use strix_scan for authorized live URLs)";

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

impl Harness for OpenHack {
    fn id(&self) -> &'static str {
        "openhack"
    }

    fn label(&self) -> &'static str {
        "OpenHack"
    }

    fn launch(&self, request: &Value) -> Result<Launch, String> {
        let target = text_field(request, "target", 4096)?.trim().to_owned();
        if target.is_empty() {
            return Err(
                "A directory path under /workspace (./path or /workspace/path) is required".into(),
            );
        }
        if looks_like_url(&target) {
            return Err(URL_REFUSED.into());
        }
        let path = workspace::resolve(&target, "A target", false)?;
        let raw_mode = text_field(request, "mode", 16)?.trim().to_owned();
        let mode = match raw_mode.as_str() {
            "" => "quick".to_owned(),
            mode if MODES.contains(&mode) => mode.to_owned(),
            "pentest" => return Err(PENTEST_REFUSED.into()),
            _ => return Err("Unknown scan mode (use quick or standard)".into()),
        };
        let instruction = text_field(request, "instruction", 4000)
            .map_err(|_| "Focus notes must be text (maximum 4000 characters)".to_owned())?;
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
        Ok(Launch {
            argv,
            target: target.clone(),
            mode,
            instruction,
            params: json!({
                "target": target,
                "max_duration_minutes": max_duration_minutes,
            }),
        })
    }

    fn outcome(&self, code: i32) -> RunStatus {
        match code {
            0 => RunStatus::Completed,
            2 => RunStatus::Findings,
            _ => RunStatus::Failed,
        }
    }

    fn agent_tool(&self) -> Option<AgentTool> {
        Some(AgentTool {
            name: "openhack",
            description: "OpenHack, an AI security scanner for source code directories under /workspace. Reads source files in the directory, investigates security flaws using Swarm's cyber model across multiple independent review passes, and writes source-derived proof-of-concept notes without executing code or contacting a live host (no live-target authorization needed). Takes a ./path or /workspace/path directory; URL pentests are not supported here (use strix_scan for authorized live URLs). Modes: quick (default, faster pass) or standard (deeper review). Optional instruction adds focus notes; max_duration_minutes limits runtime (1 to 120, default 30). Returns the run status, its report files, and the start of findings.md.",
            parameters: json!({
                "type": "object",
                "properties": {
                    "target": {
                        "type": "string",
                        "description": "Directory under /workspace to scan (./path or /workspace/path)"
                    },
                    "mode": {
                        "type": "string",
                        "enum": MODES,
                        "description": "Scan depth: quick (default) or standard"
                    },
                    "instruction": {
                        "type": "string",
                        "description": "Optional focus notes (routes, auth flows, or areas to prioritize)"
                    },
                    "max_duration_minutes": {
                        "type": "integer",
                        "minimum": MIN_DURATION_MINUTES,
                        "maximum": MAX_DURATION_MINUTES,
                        "description": "Time limit in minutes; default 30"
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
        _session: &SessionGrants,
    ) -> Result<Value, Hold> {
        if let Some(fields) = request.as_object_mut() {
            fields.remove("engagement");
        }
        // Validate up front so URLs, workspace escapes, and unsupported modes
        // return Hold::Refused immediately before reaching the run manager.
        self.launch(&request).map_err(Hold::Refused)?;
        Ok(request)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_launcher_argv_for_quick_and_standard_modes() {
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

        // A directory whose name starts with dashes stays literal behind `--path=`.
        let dashed = OpenHack.launch(&json!({"target": "./--config"})).unwrap();
        assert_eq!(dashed.argv[1], "--path=/workspace/--config");
        assert!(!dashed.argv.iter().any(|arg| arg.starts_with("--config")));
    }

    #[test]
    fn refuses_bad_arguments_and_pentest_mode() {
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
        ] {
            assert!(OpenHack.launch(&request).is_err(), "{request}");
        }

        let pentest_err = OpenHack
            .launch(&json!({"target": "./app", "mode": "pentest"}))
            .unwrap_err();
        assert!(
            pentest_err.contains("pentest mode is not enabled"),
            "{pentest_err}"
        );
    }

    #[test]
    fn refuses_out_of_scope_urls_and_remote_targets() {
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
                "launch should refuse {target}"
            );
            assert!(
                matches!(
                    OpenHack.prepare_agent_request(
                        json!({"target": target}),
                        &SessionGrants::default(),
                    ),
                    Err(Hold::Refused(_))
                ),
                "prepare_agent_request should refuse {target}"
            );
        }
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
    fn agent_tool_schema_and_prepare_request() {
        let tool = OpenHack.agent_tool().unwrap();
        assert_eq!(tool.name, "openhack");
        assert_eq!(tool.parameters["additionalProperties"], json!(false));
        assert!(tool.parameters["properties"].get("engagement").is_none());
        assert_eq!(OpenHack.max_concurrent(), 1);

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
    fn strix_retest_target_accepts_openhack_workspace_runs() {
        let run = crate::runs::Run {
            id: "0123456789abcdef0123456789abcdef".into(),
            harness: "openhack".into(),
            target: "./app".into(),
            mode: "quick".into(),
            instruction: String::new(),
            params: json!({"target": "./app", "max_duration_minutes": 30}),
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
        assert_eq!(crate::tools::retest_target(&run).as_deref(), Some("./app"));
    }
}

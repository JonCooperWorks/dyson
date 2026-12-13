//! Mantis (google/mantis): an AI static source review of one branch of a
//! GitHub repository. The pinned launcher (`/usr/local/bin/mantis`,
//! deploy/glitch/mantis-launch.py) clones the branch, keeps
//! inference on `swarm-cyber` and exports the findings beside the run; Swarm
//! installs Mantis itself with the agent CLIs (`MANTIS_COMMIT`).
//!
//! The form's check asks GitHub, with `git ls-remote`, whether the
//! repository is reachable without credentials and which branches it has.
//! One that is not (a private repository) is asked of a GitHub MCP server
//! attached to the agent, through the launcher, which also reads it for
//! the scan.

use std::process::Command;

use serde_json::{Value, json};

use super::{AgentTool, Harness, Hold, Launch, RunStatus, SessionGrants, text_field};

const LAUNCHER: &str = "/usr/local/bin/mantis";
const MODES: [&str; 3] = ["auto", "file-by-file", "cross-functional"];
const DEFAULT_MAX_DURATION_MINUTES: u64 = 30;
const DEFAULT_TOKEN_BUDGET: u64 = 100_000;
/// Branches listed to the form; a repository with more is marked truncated.
const MAX_BRANCHES: usize = 500;

pub struct Mantis;

impl Harness for Mantis {
    fn id(&self) -> &'static str {
        "mantis"
    }

    fn label(&self) -> &'static str {
        "Mantis"
    }

    fn launch(&self, request: &Value) -> Result<Launch, String> {
        let (owner, name) = repository(&text_field(request, "repository", 300)?)?;
        let branch = text_field(request, "branch", 255)?;
        if !valid_branch(&branch) {
            return Err("Choose a branch".into());
        }
        let mode = match text_field(request, "mode", 16)?.as_str() {
            "" => "auto".to_owned(),
            mode if MODES.contains(&mode) => mode.to_owned(),
            _ => return Err("Unknown scan mode".into()),
        };
        let instruction = text_field(request, "instruction", 4000)
            .map_err(|_| "Focus must be text (maximum 4000 characters)".to_owned())?;
        let max_duration_minutes = bounded_u64(
            request,
            "max_duration_minutes",
            DEFAULT_MAX_DURATION_MINUTES,
            1,
            120,
        )?;
        let token_budget = bounded_u64(
            request,
            "token_budget",
            DEFAULT_TOKEN_BUDGET,
            10_000,
            500_000,
        )?;
        let resume_from = text_field(request, "resume_from", 32)?;
        if !resume_from.is_empty()
            && (resume_from.len() != 32
                || !resume_from
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()))
        {
            return Err("Resume source must be a Glitch run ID".into());
        }
        let url = format!("https://github.com/{owner}/{name}");
        let mut argv = vec![
            LAUNCHER.into(),
            format!("--repository={url}"),
            format!("--branch={branch}"),
            format!("--scan-mode={mode}"),
            format!("--focus={instruction}"),
            format!("--max-duration-minutes={max_duration_minutes}"),
            format!("--token-budget={token_budget}"),
        ];
        let mut params = json!({"repository": url, "branch": branch,
                               "max_duration_minutes": max_duration_minutes, "token_budget": token_budget});
        if !resume_from.is_empty() {
            argv.push(format!("--resume-from={resume_from}"));
            params["resume_from"] = json!(resume_from);
        }
        Ok(Launch {
            // The `=` form keeps user input that starts with a dash from
            // becoming a flag.
            argv,
            target: format!("{owner}/{name}@{branch}"),
            mode,
            instruction,
            params,
        })
    }

    fn check(&self, request: &Value) -> Result<Value, String> {
        let (owner, name) = repository(&text_field(request, "repository", 300)?)?;
        let url = format!("https://github.com/{owner}/{name}");
        let mut cmd = Command::new("timeout");
        cmd.args(["30", "git", "ls-remote", "--symref", "--"])
            .arg(format!("{url}.git"))
            .args(["HEAD", "refs/heads/*"]);
        crate::launcher_env::configure_git_command(&mut cmd);
        let output = cmd.output().map_err(|_| "Could not run git".to_owned())?;
        match output.status.code() {
            Some(0) => {}
            Some(124) => return Err(format!("{url} did not answer within 30 seconds")),
            _ => return private_branches(&url),
        }
        let (default, mut branches) = parse_ls_remote(&String::from_utf8_lossy(&output.stdout));
        let truncated = branches.len() > MAX_BRANCHES;
        branches.truncate(MAX_BRANCHES);
        Ok(json!({
            "repository": url,
            "default_branch": default,
            "branches": branches,
            "truncated": truncated,
        }))
    }

    fn outcome(&self, code: i32) -> RunStatus {
        // The launcher uses 2 for active findings and 3 for a budget pause.
        match code {
            0 => RunStatus::Completed,
            2 => RunStatus::Findings,
            3 => RunStatus::Paused,
            _ => RunStatus::Failed,
        }
    }

    fn agent_tool(&self) -> Option<AgentTool> {
        Some(AgentTool {
            name: "mantis_review",
            description: "Mantis, an AI static source review of one branch of a GitHub repository. Finds vulnerabilities in code without touching a live system, so it needs no authorization. Takes 5 to 30 minutes within its time limit and token budget. Leave branch empty for the default branch. Returns the run status, its report files and the start of findings.md; pass the run id to strix_scan as mantis_run to test the findings live.",
            parameters: json!({
                "type": "object",
                "properties": {
                    "repository": {"type": "string", "description": "OWNER/REPO or https://github.com/OWNER/REPO"},
                    "branch": {"type": "string", "description": "Branch to review; empty for the default branch"},
                    "mode": {"type": "string", "enum": MODES, "description": "Coverage; default auto"},
                    "instruction": {"type": "string", "description": "What to focus on"},
                    "max_duration_minutes": {"type": "integer", "minimum": 1, "maximum": 120, "description": "Default 30"},
                    "token_budget": {"type": "integer", "minimum": 10_000, "maximum": 500_000, "description": "Default 100000"}
                },
                "required": ["repository"],
                "additionalProperties": false
            }),
        })
    }

    /// No resuming for the agent; an empty branch is the repository's
    /// default branch, asked of GitHub as the form's check does.
    fn prepare_agent_request(
        &self,
        mut request: Value,
        _session: &SessionGrants,
    ) -> Result<Value, Hold> {
        if let Some(fields) = request.as_object_mut() {
            fields.remove("resume_from");
        }
        let branch = request
            .get("branch")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if branch.trim().is_empty() {
            let checked = self.check(&request).map_err(Hold::Refused)?;
            let default = checked
                .get("default_branch")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    Hold::Refused("The repository has no default branch; name one".into())
                })?;
            request["branch"] = json!(default);
        }
        Ok(request)
    }
}

fn bounded_u64(
    request: &Value,
    name: &str,
    default: u64,
    min: u64,
    max: u64,
) -> Result<u64, String> {
    match request.get(name) {
        None => Ok(default),
        Some(value) => match value.as_u64() {
            Some(number) if (min..=max).contains(&number) => Ok(number),
            _ => Err(format!("{name} must be between {min} and {max}")),
        },
    }
}

/// The default branch of a public GitHub repository, from `git ls-remote`
/// alone (30 s): never the launcher's private-repository fallback
/// ([`private_branches`]). For a run an attached agent proposes, which must
/// not reach the VM's GitHub credentials. Every failure is one message, so
/// a private repository cannot be told from a missing one.
pub(super) fn public_default_branch(input: &str) -> Result<String, String> {
    const UNREADABLE: &str = "The repository could not be read as a public GitHub repository";
    let (owner, name) = repository(input).map_err(|_| UNREADABLE.to_owned())?;
    let mut cmd = Command::new("timeout");
    cmd.args(["30", "git", "ls-remote", "--symref", "--"])
        .arg(format!("https://github.com/{owner}/{name}.git"))
        .args(["HEAD", "refs/heads/*"]);
    crate::launcher_env::configure_git_command(&mut cmd);
    let output = cmd.output().map_err(|_| UNREADABLE.to_owned())?;
    if output.status.code() != Some(0) {
        return Err(UNREADABLE.into());
    }
    parse_ls_remote(&String::from_utf8_lossy(&output.stdout))
        .0
        .ok_or_else(|| UNREADABLE.to_owned())
}

/// The branches of a repository git cannot read, from the launcher, which
/// asks a GitHub MCP server attached to this agent (or says there is
/// none). Its answer has the check's shape plus `via`, the server's name.
fn private_branches(url: &str) -> Result<Value, String> {
    let mut cmd = Command::new("timeout");
    cmd.args(["120", LAUNCHER])
        .arg(format!("--dyson-branches={url}"));
    crate::launcher_env::configure_branch_check_command(
        &mut cmd,
        std::path::Path::new(crate::launcher_env::DEFAULT_LAUNCHER_ENV),
        std::path::Path::new(crate::launcher_env::DEFAULT_MCP_CONFIG),
    );
    let output = cmd
        .output()
        .map_err(|_| "Could not run Mantis".to_owned())?;
    if output.status.code() == Some(124) {
        return Err(format!("{url} did not answer within 120 seconds"));
    }
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let reason = stderr
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .map(|l| l.trim().trim_start_matches("mantis: ").to_owned());
        return Err(
            reason.unwrap_or_else(|| format!("{url} is not reachable, or not a public repository"))
        );
    }
    serde_json::from_slice(&output.stdout).map_err(|_| "Mantis gave no branch list".to_owned())
}

/// `OWNER/REPO`, `github.com/OWNER/REPO` or `https://github.com/OWNER/REPO`
/// (optionally `.git` or a trailing slash), as GitHub's owner and name.
pub(super) fn repository(input: &str) -> Result<(String, String), String> {
    const HINT: &str = "Enter a GitHub repository: OWNER/REPO or https://github.com/OWNER/REPO";
    let mut rest = input.trim();
    for prefix in ["https://", "http://"] {
        rest = rest.strip_prefix(prefix).unwrap_or(rest);
    }
    rest = rest.strip_prefix("www.").unwrap_or(rest);
    let path = match rest.split_once('/') {
        Some((host, path)) if host.eq_ignore_ascii_case("github.com") => path,
        _ => rest,
    };
    let path = path.strip_suffix('/').unwrap_or(path);
    let path = path.strip_suffix(".git").unwrap_or(path);
    let (owner, name) = path.split_once('/').ok_or(HINT)?;
    let owner_ok = (1..=39).contains(&owner.len())
        && owner
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        && !owner.starts_with('-');
    let name_ok = (1..=100).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        && name != "."
        && name != "..";
    if owner_ok && name_ok {
        Ok((owner.to_owned(), name.to_owned()))
    } else {
        Err(HINT.into())
    }
}

/// A branch name git accepts that cannot be read as an option or a path
/// outside refs/heads.
pub(super) fn valid_branch(name: &str) -> bool {
    (1..=255).contains(&name.len())
        && name.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'+' | b'@' | b'-')
        })
        && !name.starts_with(['-', '/'])
        && !name.ends_with('/')
        && !name.to_ascii_lowercase().ends_with(".lock")
        && !name.contains("..")
        && !name.contains("//")
}

/// The default branch and every branch, default first, from
/// `git ls-remote --symref <url> HEAD refs/heads/*`.
fn parse_ls_remote(text: &str) -> (Option<String>, Vec<String>) {
    let mut default = None;
    let mut branches = Vec::new();
    for line in text.lines() {
        if let Some(head) = line
            .strip_prefix("ref: refs/heads/")
            .and_then(|l| l.strip_suffix("\tHEAD"))
        {
            default = Some(head.to_owned());
        } else if let Some((_, reference)) = line.split_once('\t')
            && let Some(branch) = reference.strip_prefix("refs/heads/")
            && valid_branch(branch)
        {
            branches.push(branch.to_owned());
        }
    }
    branches.sort_by(|a, b| {
        (Some(a) != default.as_ref())
            .cmp(&(Some(b) != default.as_ref()))
            .then_with(|| a.cmp(b))
    });
    (default, branches)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repositories_are_read_in_every_usual_form() {
        for input in [
            "google/mantis",
            "github.com/google/mantis",
            "https://github.com/google/mantis",
            "https://www.github.com/google/mantis.git",
            " http://GitHub.com/google/mantis/ ",
        ] {
            assert_eq!(
                repository(input).unwrap(),
                ("google".to_owned(), "mantis".to_owned()),
                "{input}"
            );
        }
        for input in [
            "",
            "google",
            "https://gitlab.com/google/mantis",
            "google/mantis/tree/main",
            "-x/repo",
            "google/..",
            "google/repo name",
            "file:///etc/passwd",
            "git@github.com:google/mantis.git",
        ] {
            assert!(repository(input).is_err(), "{input}");
        }
    }

    #[test]
    fn arguments_are_literal_and_the_launcher_is_fixed() {
        let launch = Mantis
            .launch(&json!({
                "repository": "google/mantis",
                "branch": "release/1.0",
                "instruction": "--sandbox=gce $(touch /tmp/evil)",
            }))
            .unwrap();
        assert_eq!(
            launch.argv,
            [
                "/usr/local/bin/mantis",
                "--repository=https://github.com/google/mantis",
                "--branch=release/1.0",
                "--scan-mode=auto",
                "--focus=--sandbox=gce $(touch /tmp/evil)",
                "--max-duration-minutes=30",
                "--token-budget=100000",
            ]
        );
        assert_eq!(launch.target, "google/mantis@release/1.0");
        assert_eq!(
            launch.params,
            json!({"repository": "https://github.com/google/mantis", "branch": "release/1.0",
                   "max_duration_minutes": 30, "token_budget": 100_000})
        );
        let resume = Mantis
            .launch(&json!({"repository": "google/mantis", "branch": "main",
                                          "resume_from": "a".repeat(32)}))
            .unwrap();
        assert_eq!(
            resume.argv.last().unwrap(),
            &format!("--resume-from={}", "a".repeat(32))
        );
        assert_eq!(resume.params["resume_from"], "a".repeat(32));
    }

    #[test]
    fn bad_requests_are_refused() {
        for request in [
            json!({}),
            json!({"repository": "google/mantis"}),
            json!({"repository": "google/mantis", "branch": "--upload-pack=x"}),
            json!({"repository": "google/mantis", "branch": "../../etc"}),
            json!({"repository": "google/mantis", "branch": "main", "mode": "deep"}),
            json!({"repository": "google/mantis", "branch": "main", "instruction": "x".repeat(4001)}),
            json!({"repository": "google/mantis", "branch": "main", "max_duration_minutes": 121}),
            json!({"repository": "google/mantis", "branch": "main", "max_duration_minutes": "30"}),
            json!({"repository": "google/mantis", "branch": "main", "token_budget": 500_001}),
            json!({"repository": "google/mantis", "branch": "main", "resume_from": "../escape"}),
            json!({"repository": 7, "branch": "main"}),
        ] {
            assert!(Mantis.launch(&request).is_err(), "{request}");
        }
    }

    #[test]
    fn ls_remote_lists_the_default_branch_first() {
        let text = "ref: refs/heads/main\tHEAD\n\
                    1111111111111111111111111111111111111111\tHEAD\n\
                    2222222222222222222222222222222222222222\trefs/heads/feature/x\n\
                    3333333333333333333333333333333333333333\trefs/heads/main\n\
                    4444444444444444444444444444444444444444\trefs/heads/dev\n\
                    5555555555555555555555555555555555555555\trefs/heads/-bad\n";
        assert_eq!(
            parse_ls_remote(text),
            (
                Some("main".to_owned()),
                vec!["main".to_owned(), "dev".to_owned(), "feature/x".to_owned()]
            )
        );
        assert_eq!(parse_ls_remote(""), (None, vec![]));
    }

    #[test]
    fn the_agent_cannot_resume_and_a_named_branch_needs_no_check() {
        let prepared = Mantis
            .prepare_agent_request(
                json!({"repository": "google/mantis", "branch": "main", "resume_from": "a".repeat(32)}),
                &SessionGrants::default(),
            )
            .unwrap();
        assert_eq!(
            prepared,
            json!({"repository": "google/mantis", "branch": "main"})
        );
        assert!(matches!(
            Mantis.prepare_agent_request(
                json!({"repository": "not a repo"}),
                &SessionGrants::default()
            ),
            Err(Hold::Refused(_))
        ));
    }

    #[test]
    fn exit_codes() {
        assert_eq!(Mantis.outcome(0), RunStatus::Completed);
        assert_eq!(Mantis.outcome(2), RunStatus::Findings);
        assert_eq!(Mantis.outcome(3), RunStatus::Paused);
        assert_eq!(Mantis.outcome(1), RunStatus::Failed);
    }
}

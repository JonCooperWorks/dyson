//! Runs an attached analyst proposes (`request_run`) and the operator
//! approves (`docs/plans/glitch_companion_agent.md`, Ledger access).
//!
//! A proposal is `{harness, target, mode?, instruction?}` and nothing
//! else. It goes through the harness's agent-facing path, exactly what
//! the parent agent's call would: its [`AgentTool`] fields (only those it
//! declares) and [`Harness::prepare_agent_request`] with **no** session
//! grants, then [`Harness::launch`]. So it can carry nothing the parent
//! agent could not ask for: no engagement, auth file, schema, all-methods
//! flag, resume or retest source, Mantis run, finding, or local path.
//!
//! At approval the request is rebuilt from the stored event, and the only
//! authority added is the engagement boundary the operator typed for the
//! target's exact host, validated as the tool's own form validates it.

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};
use url::Url;

use super::{Approval, Harness, Hold, SessionGrants, engagement, workspace};

/// Fields that carry or imply authority: never in a proposed run.
const FORBIDDEN: [&str; 9] = [
    "engagement",
    "auth_file",
    "schema",
    "all_methods",
    "resume_from",
    "retest_run",
    "mantis_run",
    "finding",
    "investigation",
];

/// What the analyst proposed (the stored request event's fields).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Proposal<'a> {
    pub harness: &'a str,
    pub target: &'a str,
    pub mode: Option<&'a str>,
    pub instruction: &'a str,
}

/// What validation found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Checked {
    pub needs_engagement: bool,
    /// As the URL parser normalises it (punycode), when the target names a
    /// host.
    pub target_host: Option<String>,
}

/// A target naming this VM's files rather than a remote system.
fn local(target: &str) -> bool {
    workspace::is_local(target)
        || target.starts_with('.')
        || target.starts_with('~')
        || target.starts_with('\\')
        || target.to_ascii_lowercase().starts_with("file:")
}

/// The host a target names: an http(s) URL's, or a bare host name's.
pub(crate) fn target_host(target: &str) -> Option<String> {
    let target = target.trim();
    if let Ok(url) = Url::parse(target)
        && matches!(url.scheme(), "http" | "https")
    {
        return url.host_str().map(str::to_ascii_lowercase);
    }
    if target.is_empty()
        || target
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '/' | ':' | '@' | '?' | '#' | '\\'))
    {
        return None;
    }
    Url::parse(&format!("https://{target}/"))
        .ok()?
        .host_str()
        .map(str::to_ascii_lowercase)
}

/// The harness and the request in its agent tool's own field names.
fn agent_request<'h>(
    harnesses: &'h [Box<dyn Harness>],
    proposal: &Proposal<'_>,
) -> Result<(&'h dyn Harness, Value), String> {
    let harness = harnesses
        .iter()
        .find(|h| h.id() == proposal.harness)
        .ok_or_else(|| format!("Unknown harness {:?}", cut(proposal.harness)))?;
    let tool = harness
        .agent_tool()
        .ok_or_else(|| format!("{} cannot be requested", harness.label()))?;
    let declared = tool.parameters["properties"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    let target = proposal.target.trim();
    if target.is_empty() {
        return Err("A target is required".into());
    }
    if local(target) {
        return Err("A requested run cannot target a local path".into());
    }
    let mut request = Map::new();
    let field = ["target", "repository"]
        .into_iter()
        .find(|name| declared.contains_key(*name))
        .ok_or_else(|| {
            format!(
                "{} takes no target and cannot be requested",
                harness.label()
            )
        })?;
    request.insert(field.into(), json!(target));
    if let Some(mode) = proposal.mode.filter(|mode| !mode.is_empty()) {
        if !declared.contains_key("mode") {
            return Err(format!("{} takes no mode", harness.label()));
        }
        request.insert("mode".into(), json!(mode));
    }
    if !proposal.instruction.is_empty() {
        if !declared.contains_key("instruction") {
            return Err(format!("{} takes no instruction", harness.label()));
        }
        request.insert("instruction".into(), json!(proposal.instruction));
    }
    Ok((harness.as_ref(), Value::Object(request)))
}

fn cut(text: &str) -> String {
    text.chars().take(64).collect()
}

/// Whatever the harness made of the request carries no authority field
/// (a boundary is added only at approval, by the operator).
fn no_authority(request: &Value, boundary_allowed: bool) -> Result<(), String> {
    for name in FORBIDDEN {
        if name == "engagement" && boundary_allowed {
            continue;
        }
        if request.get(name).is_some_and(|value| !value.is_null()) {
            return Err(format!("A requested run cannot carry {name}"));
        }
    }
    Ok(())
}

/// A stand-in boundary, used only to run `launch` over the rest of a
/// request that will need the operator's; never stored or started.
fn placeholder(host: &str) -> Result<Value, String> {
    engagement::boundary_for_host(
        &json!({"engagement": {
            "authorization": "validation only", "rules_of_engagement": "validation only",
            "exclusions": "validation only", "stop_conditions": "validation only",
            "in_scope_host": host, "max_requests_per_second": 1.0,
            "max_duration_minutes": 10, "automated_testing_allowed": true,
        }}),
        host,
    )
}

fn grants(host: &str, boundary: Value) -> SessionGrants {
    SessionGrants {
        boundaries: BTreeMap::from([(host.to_owned(), boundary)]),
    }
}

/// Validate a proposal when it is posted: the agent-facing path with no
/// grants, then `launch` (with a stand-in boundary when the run will need
/// the operator's). Blocking: Mantis and Source scan may ask GitHub for a
/// default branch.
pub(crate) fn check(
    harnesses: &[Box<dyn Harness>],
    proposal: &Proposal<'_>,
) -> Result<Checked, String> {
    check_with(harnesses, proposal, &super::mantis::public_default_branch)
}

/// [`check`] with the public-repository branch lookup given. A tool that
/// takes a branch (Mantis, Source scan) gets the repository's default
/// branch from `default_branch` first, so its `prepare_agent_request`
/// never runs its own check and the private-repository fallback
/// (`--dyson-branches`, the VM's GitHub MCP server) is unreachable from a
/// proposal. The operator's approval may use the full path.
pub(crate) fn check_with(
    harnesses: &[Box<dyn Harness>],
    proposal: &Proposal<'_>,
    default_branch: &dyn Fn(&str) -> Result<String, String>,
) -> Result<Checked, String> {
    let (harness, mut request) = agent_request(harnesses, proposal)?;
    let takes_branch = harness
        .agent_tool()
        .is_some_and(|tool| tool.parameters["properties"].get("branch").is_some());
    if takes_branch {
        let branch = default_branch(proposal.target.trim())?;
        request["branch"] = json!(branch);
    }
    match harness.prepare_agent_request(request.clone(), &SessionGrants::default()) {
        Err(Hold::Refused(message)) => Err(message),
        Err(Hold::Approval(Approval::EngagementBoundary { host, .. })) => {
            let prepared = harness
                .prepare_agent_request(request, &grants(&host, placeholder(&host)?))
                .map_err(|hold| match hold {
                    Hold::Refused(message) => message,
                    Hold::Approval(_) => "The run could not be validated".into(),
                })?;
            no_authority(&prepared, true)?;
            harness.launch(&prepared)?;
            Ok(Checked {
                needs_engagement: true,
                target_host: Some(host),
            })
        }
        Ok(prepared) => {
            no_authority(&prepared, false)?;
            harness.launch(&prepared)?;
            Ok(Checked {
                needs_engagement: false,
                target_host: target_host(proposal.target),
            })
        }
    }
}

/// The run request to start for an approved proposal: rebuilt from the
/// stored proposal, re-validated, with `engagement` (what the operator
/// typed) as the only authority, for the target's exact host. A harness
/// that needs no boundary refuses one. Blocking, like [`check`].
pub(crate) fn approved(
    harnesses: &[Box<dyn Harness>],
    proposal: &Proposal<'_>,
    engagement: Option<&Value>,
) -> Result<Value, String> {
    let (harness, request) = agent_request(harnesses, proposal)?;
    let mut prepared =
        match harness.prepare_agent_request(request.clone(), &SessionGrants::default()) {
            Err(Hold::Refused(message)) => return Err(message),
            Err(Hold::Approval(Approval::EngagementBoundary { host, .. })) => {
                let typed = engagement
                    .ok_or_else(|| format!("This run needs your engagement boundary for {host}"))?;
                let boundary = engagement::boundary_for_host(&json!({"engagement": typed}), &host)?;
                let prepared = harness
                    .prepare_agent_request(request, &grants(&host, boundary))
                    .map_err(|hold| match hold {
                        Hold::Refused(message) => message,
                        Hold::Approval(_) => "The boundary does not cover this run".into(),
                    })?;
                no_authority(&prepared, true)?;
                prepared
            }
            Ok(prepared) => {
                if engagement.is_some() {
                    return Err(format!(
                        "{} takes no engagement boundary for this target",
                        harness.label()
                    ));
                }
                no_authority(&prepared, false)?;
                prepared
            }
        };
    prepared["harness"] = json!(harness.id());
    harness.launch(&prepared)?;
    Ok(prepared)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proposal<'a>(harness: &'a str, target: &'a str) -> Proposal<'a> {
        Proposal {
            harness,
            target,
            mode: None,
            instruction: "",
        }
    }

    fn boundary(host: &str) -> Value {
        json!({
            "authorization": "Example program authorizes this host",
            "rules_of_engagement": "Automated web testing is allowed",
            "exclusions": "None", "stop_conditions": "Stop on instability",
            "in_scope_host": host, "max_requests_per_second": 1.0,
            "max_duration_minutes": 30, "automated_testing_allowed": true
        })
    }

    #[test]
    fn a_web_target_needs_the_operators_boundary_and_names_its_host() {
        let all = super::super::all();
        let checked = check(&all, &proposal("strix", "https://Shop.Example.com/login")).unwrap();
        assert_eq!(
            checked,
            Checked {
                needs_engagement: true,
                target_host: Some("shop.example.com".into())
            }
        );
        // An IDN host is shown as the URL parser normalises it.
        let checked = check(&all, &proposal("strix", "https://bücher.example/")).unwrap();
        assert_eq!(
            checked.target_host.as_deref(),
            Some("xn--bcher-kva.example")
        );
        let oh_pentest = check(
            &all,
            &Proposal {
                harness: "openhack",
                target: "https://Shop.Example.com/login",
                mode: Some("pentest"),
                instruction: "",
            },
        )
        .unwrap();
        assert_eq!(
            oh_pentest,
            Checked {
                needs_engagement: true,
                target_host: Some("shop.example.com".into())
            }
        );
        let image = check(&all, &proposal("imagescan", "nginx:1.25")).unwrap();
        assert_eq!(
            image,
            Checked {
                needs_engagement: false,
                target_host: None
            }
        );
    }

    #[test]
    fn local_paths_internal_hosts_and_unrequestable_tools_are_refused() {
        let all = super::super::all();
        for target in [
            "./app",
            "../etc",
            "/workspace/app",
            "~/app",
            ".",
            "file:///etc/passwd",
        ] {
            for harness in ["strix", "imagescan", "sourcescan", "openhack"] {
                let refused = check(&all, &proposal(harness, target)).unwrap_err();
                assert!(
                    refused.contains("local path"),
                    "{harness} {target}: {refused}"
                );
            }
        }
        for target in [
            "https://app.example.com/",
            "http://127.0.0.1:8080/",
            "http://169.254.169.254/",
        ] {
            assert!(
                check(&all, &proposal("openhack", target)).is_err(),
                "openhack proposal should refuse {target}"
            );
        }
        for target in [
            "http://127.0.0.1:8080/",
            "http://169.254.169.254/",
            "http://10.0.0.1/",
        ] {
            assert!(
                check(
                    &all,
                    &Proposal {
                        harness: "openhack",
                        target,
                        mode: Some("pentest"),
                        instruction: "",
                    }
                )
                .is_err(),
                "openhack pentest proposal should refuse {target}"
            );
        }
        for target in [
            "http://169.254.169.254/",
            "http://localhost:9000/",
            "http://10.0.0.1/",
        ] {
            assert!(check(&all, &proposal("strix", target)).is_err(), "{target}");
        }
        assert!(check(&all, &proposal("report", "x")).is_err());
        assert!(check(&all, &proposal("nope", "x")).is_err());
        // A harness that takes no instruction refuses one rather than
        // dropping it silently.
        let mut with_instruction = proposal("surface", "example.com");
        with_instruction.instruction = "be gentle";
        assert!(
            check(&all, &with_instruction)
                .unwrap_err()
                .contains("instruction")
        );
    }

    #[test]
    fn approval_adds_only_the_boundary_typed_for_the_exact_host() {
        let all = super::super::all();
        let web = proposal("strix", "https://shop.example.com/");
        let approved = approved(&all, &web, Some(&boundary("shop.example.com"))).unwrap();
        assert_eq!(approved["harness"], "strix");
        assert_eq!(approved["engagement"]["in_scope_host"], "shop.example.com");
        for key in ["mantis_run", "retest_run", "finding", "auth_file"] {
            assert!(approved.get(key).is_none(), "{key}");
        }
        // No boundary, or one for another host: refused.
        assert!(
            super::approved(&all, &web, None)
                .unwrap_err()
                .contains("boundary")
        );
        assert!(
            super::approved(&all, &web, Some(&boundary("other.example.com")))
                .unwrap_err()
                .contains("in-scope host")
        );
        // A tool with no boundary refuses one.
        let image = proposal("imagescan", "nginx:1.25");
        assert!(super::approved(&all, &image, None).is_ok());
        assert!(super::approved(&all, &image, Some(&boundary("nginx"))).is_err());
        // An API test never gets the operator's auth file or all methods.
        let api = proposal("apitest", "https://api.example.com/");
        let approved = super::approved(&all, &api, Some(&boundary("api.example.com"))).unwrap();
        assert!(approved.get("auth_file").is_none() && approved.get("all_methods").is_none());
    }

    #[test]
    fn hosts_are_read_as_the_url_parser_reads_them() {
        assert_eq!(
            target_host("https://A.example.com:8443/x").as_deref(),
            Some("a.example.com")
        );
        assert_eq!(
            target_host("bücher.example").as_deref(),
            Some("xn--bcher-kva.example")
        );
        assert_eq!(target_host("acme/api"), None);
        assert_eq!(target_host("nginx:1.25"), None);
    }

    /// A harness that records what its agent-facing path was given and
    /// fails the test if it would run its own (private-capable) check.
    struct Branchy(std::sync::Mutex<Vec<Value>>);

    impl Harness for Branchy {
        fn id(&self) -> &'static str {
            "branchy"
        }
        fn label(&self) -> &'static str {
            "Branchy"
        }
        fn launch(&self, request: &Value) -> Result<super::super::Launch, String> {
            Ok(super::super::Launch {
                argv: vec!["/bin/true".into()],
                target: request["repository"].as_str().unwrap_or_default().into(),
                mode: String::new(),
                instruction: String::new(),
                params: Value::Null,
            })
        }
        fn outcome(&self, _: i32) -> super::super::RunStatus {
            super::super::RunStatus::Completed
        }
        fn agent_tool(&self) -> Option<super::super::AgentTool> {
            Some(super::super::AgentTool {
                name: "branchy",
                description: "",
                parameters: json!({"type": "object", "properties": {"repository": {}, "branch": {}}}),
            })
        }
        fn check(&self, _: &Value) -> Result<Value, String> {
            panic!("the private-capable check ran on the request path");
        }
        fn prepare_agent_request(&self, request: Value, _: &SessionGrants) -> Result<Value, Hold> {
            assert!(
                request["branch"].as_str().is_some_and(|b| !b.is_empty()),
                "prepare would run its own check: {request}"
            );
            self.0.lock().unwrap().push(request.clone());
            Ok(request)
        }
    }

    #[test]
    fn a_proposed_repository_never_reaches_the_private_branch_fallback() {
        let harnesses: Vec<Box<dyn Harness>> = vec![Box::new(Branchy(std::sync::Mutex::default()))];
        let found = |_: &str| Ok::<_, String>("main".to_owned());
        let checked = check_with(&harnesses, &proposal("branchy", "acme/api"), &found).unwrap();
        assert!(!checked.needs_engagement);
        // The lookup failing (private, missing or offline alike) refuses,
        // with one message, before the harness is asked anything.
        let unreadable = |_: &str| {
            Err::<String, _>(
                "The repository could not be read as a public GitHub repository".to_owned(),
            )
        };
        let refused =
            check_with(&harnesses, &proposal("branchy", "acme/secret"), &unreadable).unwrap_err();
        assert!(refused.contains("public GitHub repository"), "{refused}");
        // The real Mantis and Source scan get their branch the same way,
        // so their own check (with its private fallback) never runs.
        let all = super::super::all();
        for harness in ["mantis", "sourcescan"] {
            let refused =
                check_with(&all, &proposal(harness, "acme/secret"), &unreadable).unwrap_err();
            assert!(refused.contains("public GitHub repository"), "{harness}");
            check_with(&all, &proposal(harness, "acme/api"), &found).unwrap();
        }
        // An invalid repository name gets the same message from the
        // public lookup.
        assert_eq!(
            super::super::mantis::public_default_branch("not a repository").unwrap_err(),
            "The repository could not be read as a public GitHub repository"
        );
    }
}

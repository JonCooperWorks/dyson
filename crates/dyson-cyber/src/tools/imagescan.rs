//! Image scan: Trivy over one container image from a public registry, or
//! over infrastructure-as-code under /workspace (Dockerfiles, Kubernetes
//! manifests, Terraform, Helm, compose). Deterministic and token-free. The
//! pinned launcher (`/usr/local/bin/glitch-imagescan`,
//! deploy/glitch/imagescan-launch.py) runs Trivy from the Strix
//! sandbox image: Trivy pulls the image itself (no docker socket), and a
//! workspace path is mounted read-only with no network.
//!
//! A GitHub repository is not a target here: Source scan reads repositories
//! (its IaC included). Pulling a public image touches only its registry, so
//! no engagement boundary is needed; the registry passes the address
//! policy (`address::check_name`) and a configuration path the workspace
//! rule (`workspace::resolve`).

use serde_json::{Value, json};

use super::{AgentTool, Harness, Launch, RunStatus, address, text_field, workspace};

const LAUNCHER: &str = "/usr/local/bin/glitch-imagescan";
const MODES: [&str; 2] = ["quick", "standard"];
const KINDS: [&str; 2] = ["image", "config"];
const MAX_TARGET: usize = 4096;
/// Docker's own limit on a repository name.
const MAX_NAME: usize = 255;

pub struct Imagescan;

impl Harness for Imagescan {
    fn id(&self) -> &'static str {
        "imagescan"
    }

    fn label(&self) -> &'static str {
        "Image scan"
    }

    fn launch(&self, request: &Value) -> Result<Launch, String> {
        let target = text_field(request, "target", MAX_TARGET)?.trim().to_owned();
        if target.is_empty() {
            return Err("Enter an image reference or a path under /workspace".into());
        }
        let local = workspace::is_local(&target);
        let kind = text_field(request, "kind", 16)?;
        let kind = match kind.as_str() {
            "" if local => "config",
            "" => "image",
            kind if KINDS.contains(&kind) => kind,
            _ => return Err("Unknown target kind".into()),
        };
        let mode = match text_field(request, "mode", 16)?.as_str() {
            "" => "standard".to_owned(),
            mode if MODES.contains(&mode) => mode.to_owned(),
            _ => return Err("Unknown scan mode".into()),
        };
        let resolved = if kind == "config" {
            workspace_path(&target)?
        } else {
            image_reference(&target)?;
            target.clone()
        };
        Ok(Launch {
            // The `=` form keeps user input that starts with a dash from
            // becoming a flag.
            argv: vec![
                LAUNCHER.into(),
                format!("--kind={kind}"),
                format!("--target={resolved}"),
                format!("--mode={mode}"),
            ],
            target,
            mode,
            instruction: String::new(),
            params: json!({"kind": kind}),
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
        2
    }

    fn agent_tool(&self) -> Option<AgentTool> {
        Some(AgentTool {
            name: "image_scan",
            description: "Image scan: Trivy over a container image from a public registry (vulnerable OS and language packages with the versions that fix them, image misconfiguration such as running as root, embedded secrets with values redacted), or over infrastructure-as-code under /workspace (Dockerfile, Kubernetes manifests, Terraform, Helm, compose). Deterministic, uses no tokens, needs no authorization, usually under 5 minutes. Not for GitHub repositories (use the source tools). Returns the run status, its report files and the start of findings.md, which leads with what to upgrade.",
            parameters: json!({
                "type": "object",
                "properties": {
                    "target": {"type": "string", "description": "Image reference (alpine:3.12, ghcr.io/owner/app:1.2, nginx@sha256:...) or ./path under /workspace"},
                    "kind": {"type": "string", "enum": KINDS, "description": "image or config; default: config for a ./path, else image"},
                    "mode": {"type": "string", "enum": MODES, "description": "quick: critical and high only, no secret scan; default standard"}
                },
                "required": ["target"],
                "additionalProperties": false
            }),
        })
    }
}

/// A `./`, `../` or `/` path under the workspace rule.
fn workspace_path(target: &str) -> Result<String, String> {
    Ok(workspace::resolve(target, "A configuration path", false)?
        .display()
        .to_string())
}

/// One part of an image reference, as Trivy will read it.
#[derive(Debug, PartialEq, Eq)]
struct Reference<'a> {
    registry: Option<&'a str>,
    repository: &'a str,
    tag: Option<&'a str>,
    digest: Option<&'a str>,
}

/// An image reference in the distribution grammar
/// (`[registry[:port]/]path[:tag][@sha256:hex]`), from a public registry:
/// no scheme, credentials, whitespace or leading `-`, and no registry that
/// only resolves inside a private network (localhost, IP literals,
/// `.local`, `.internal`, `.svc` and the like). deploy/glitch/
/// imagescan-launch.py checks the same grammar again.
fn image_reference(input: &str) -> Result<Reference<'_>, String> {
    const HINT: &str =
        "Enter an image reference: name:tag, registry/owner/name:tag or name@sha256:<digest>";
    if input.is_empty()
        || input.len() > 512
        || input.starts_with('-')
        || !input.is_ascii()
        || input
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
        || input.contains("://")
    {
        return Err(HINT.into());
    }
    let (rest, digest) = match input.split_once('@') {
        Some((rest, digest)) => {
            let hex = digest.strip_prefix("sha256:").ok_or(HINT)?;
            if hex.len() != 64 || !hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
                return Err(HINT.into());
            }
            (rest, Some(digest))
        }
        None => (input, None),
    };
    // A first component with a dot or a port, or `localhost`, is a registry.
    let (registry, path) = match rest.split_once('/') {
        Some((first, path)) if first.contains(['.', ':']) || first == "localhost" => {
            (Some(first), path)
        }
        _ => (None, rest),
    };
    // A tag follows the last colon after the last slash.
    let last = path.rsplit('/').next().unwrap_or(path);
    let (repository, tag) = match last.split_once(':') {
        Some((_, tag)) => (&path[..path.len() - tag.len() - 1], Some(tag)),
        None => (path, None),
    };
    if repository.is_empty()
        || repository.len() > MAX_NAME
        || !repository.split('/').all(path_component)
        || !tag.is_none_or(valid_tag)
    {
        return Err(HINT.into());
    }
    if let Some(registry) = registry {
        public_registry(registry)?;
    }
    Ok(Reference {
        registry,
        repository,
        tag,
        digest,
    })
}

/// `[a-z0-9]+((\.|_|__|-+)[a-z0-9]+)*`
fn path_component(part: &str) -> bool {
    let alnum = |b: &u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    let bytes = part.as_bytes();
    if !bytes.first().is_some_and(alnum) || !bytes.last().is_some_and(alnum) {
        return false;
    }
    let mut separator = String::new();
    for b in bytes {
        if alnum(b) {
            if !separator.is_empty()
                && !matches!(separator.as_str(), "." | "_" | "__")
                && !separator.bytes().all(|s| s == b'-')
            {
                return false;
            }
            separator.clear();
        } else if matches!(b, b'.' | b'_' | b'-') {
            separator.push(*b as char);
        } else {
            return false;
        }
    }
    true
}

/// `[A-Za-z0-9_][A-Za-z0-9_.-]{0,127}`
fn valid_tag(tag: &str) -> bool {
    (1..=128).contains(&tag.len())
        && !tag.starts_with(['.', '-'])
        && tag
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// A DNS name with an optional port that is not a literal address and
/// passes the address policy ([`address::check_name`]).
fn public_registry(registry: &str) -> Result<(), String> {
    const PRIVATE: &str =
        "Only public registries can be scanned (no localhost, IP addresses or internal names)";
    let (host, port) = match registry.rsplit_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (registry, None),
    };
    if let Some(port) = port
        && !port.parse::<u16>().is_ok_and(|p| p > 0)
    {
        return Err("The registry port must be a number from 1 to 65535".into());
    }
    let labels: Vec<&str> = host.split('.').collect();
    let label_ok = |label: &&str| {
        (1..=63).contains(&label.len())
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            && !label.starts_with('-')
            && !label.ends_with('-')
    };
    if host.len() > 253 || !labels.iter().all(label_ok) {
        return Err("The registry must be a host name".into());
    }
    let numeric = labels
        .last()
        .is_some_and(|tld| tld.bytes().all(|b| b.is_ascii_digit()));
    if numeric || address::check_name(host).is_err() {
        return Err(PRIVATE.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_references_in_every_usual_form() {
        for (input, registry, repository, tag, digest) in [
            ("alpine", None, "alpine", None, None),
            ("alpine:3.12", None, "alpine", Some("3.12"), None),
            (
                "library/alpine:3.12",
                None,
                "library/alpine",
                Some("3.12"),
                None,
            ),
            (
                "ghcr.io/owner/app:v1.2_rc-1",
                Some("ghcr.io"),
                "owner/app",
                Some("v1.2_rc-1"),
                None,
            ),
            (
                "registry.example.com:5000/team/sub/app",
                Some("registry.example.com:5000"),
                "team/sub/app",
                None,
                None,
            ),
            (
                "quay.io/a__b/c-d.e:latest",
                Some("quay.io"),
                "a__b/c-d.e",
                Some("latest"),
                None,
            ),
        ] {
            assert_eq!(
                image_reference(input).unwrap(),
                Reference {
                    registry,
                    repository,
                    tag,
                    digest
                },
                "{input}"
            );
        }
        let pinned = format!("nginx:1.27@sha256:{}", "a".repeat(64));
        let parsed = image_reference(&pinned).unwrap();
        assert_eq!(parsed.tag, Some("1.27"));
        assert_eq!(
            parsed.digest,
            Some(format!("sha256:{}", "a".repeat(64)).as_str())
        );
    }

    #[test]
    fn hostile_or_private_references_are_refused() {
        for input in [
            "",
            "-alpine",
            "--config=/etc/passwd",
            "alpine 3.12",
            "alpine\n:3.12",
            "alpine;id",
            "$(touch /tmp/x)",
            "alpine`id`",
            "https://ghcr.io/owner/app:1",
            "user:pass@ghcr.io/owner/app:1",
            "ghcr.io/owner/app@sha256:short",
            "ghcr.io/owner/app@sha512:abcd",
            "alpine@latest",
            "Alpine:3.12",
            "ghcr.io/Owner/app",
            "ghcr.io//app",
            "ghcr.io/app/",
            "app:-tag",
            "app:.tag",
            "app::tag",
            "a--_b",
            "a._b",
            "localhost/app",
            "localhost:5000/app",
            "127.0.0.1:5000/app",
            "10.0.0.5/app:1",
            "[::1]:5000/app",
            "registry.local/app",
            "kube-registry.kube-system.svc.cluster.local:5000/app",
            "metadata.google.internal/app",
            "host.docker.internal/app",
            "registry.corp/app",
            "kube.svc:5000/app",
            "registry.example.com:0/app",
            "registry.example.com:99999/app",
            "registry.example.com:http/app",
            "-registry.example.com/app",
            "ré.example.com/app",
        ] {
            assert!(image_reference(input).is_err(), "{input:?}");
        }
        assert!(image_reference(&format!("app:{}", "t".repeat(129))).is_err());
        assert!(image_reference(&format!("{}:1", "a".repeat(256))).is_err());
        assert!(image_reference(&"a/".repeat(300)).is_err());
    }

    #[test]
    fn arguments_are_literal_and_the_launcher_is_fixed() {
        let launch = Imagescan
            .launch(&json!({"target": " ghcr.io/owner/app:1.0 ", "mode": "quick"}))
            .unwrap();
        assert_eq!(
            launch.argv,
            [
                "/usr/local/bin/glitch-imagescan",
                "--kind=image",
                "--target=ghcr.io/owner/app:1.0",
                "--mode=quick",
            ]
        );
        assert_eq!(launch.target, "ghcr.io/owner/app:1.0");
        assert_eq!(launch.mode, "quick");
        assert_eq!(launch.params, json!({"kind": "image"}));
        let config = Imagescan.launch(&json!({"target": "./--config"})).unwrap();
        assert_eq!(
            config.argv,
            [
                "/usr/local/bin/glitch-imagescan",
                "--kind=config",
                "--target=/workspace/--config",
                "--mode=standard",
            ]
        );
        assert_eq!(config.params, json!({"kind": "config"}));
    }

    #[test]
    fn paths_resolve_inside_the_workspace() {
        for (input, want) in [
            ("./infra/../k8s", "/workspace/k8s"),
            ("/workspace/app/Dockerfile", "/workspace/app/Dockerfile"),
        ] {
            let launch = Imagescan.launch(&json!({"target": input})).unwrap();
            assert_eq!(launch.argv[2], format!("--target={want}"), "{input}");
        }
        for input in [
            "./",
            "./kb",
            "../etc",
            "/etc/passwd",
            "/workspace/../etc",
            "./a/../../etc",
            "./../../root/.ssh",
            "./a\nb",
            "./a\u{0}b",
            // A comma, quote or `=` would add docker --mount options.
            "./x,source=/root",
            "./x\"y",
            "./--config=evil",
            "./.git/config",
            "./app/.state/src/Dockerfile",
            "/workspace/kb/testing/0123456789abcdef0123456789abcdef/.state/src",
            "./kb/testing/0123456789abcdef0123456789abcdef/Dockerfile",
        ] {
            assert!(
                Imagescan.launch(&json!({"target": input})).is_err(),
                "{input:?}"
            );
        }
        // An explicit kind is checked against the target's shape.
        assert!(
            Imagescan
                .launch(&json!({"target": "alpine:3.12", "kind": "config"}))
                .is_err()
        );
        assert!(
            Imagescan
                .launch(&json!({"target": "./Dockerfile", "kind": "image"}))
                .is_err()
        );
    }

    #[test]
    fn bad_requests_are_refused() {
        for request in [
            json!({}),
            json!({"target": "  "}),
            json!({"target": 7}),
            json!({"target": ["alpine"]}),
            json!({"target": "alpine", "mode": "deep"}),
            json!({"target": "alpine", "mode": 1}),
            json!({"target": "alpine", "kind": "repository"}),
            json!({"target": "x".repeat(4097)}),
            json!({"target": format!("./{}", "x".repeat(4095))}),
        ] {
            assert!(Imagescan.launch(&request).is_err(), "{request}");
        }
    }

    #[test]
    fn the_agent_tool_takes_no_executable_or_flags() {
        let tool = Imagescan.agent_tool().unwrap();
        assert_eq!(tool.name, "image_scan");
        let properties = tool.parameters["properties"].as_object().unwrap();
        // Sorted: key order depends on serde_json's `preserve_order`, which
        // another workspace crate turns on in a workspace build.
        let mut names = properties.keys().collect::<Vec<_>>();
        names.sort();
        assert_eq!(names, ["kind", "mode", "target"]);
        assert_eq!(Imagescan.max_concurrent(), 2);
    }

    #[test]
    fn exit_codes() {
        assert_eq!(Imagescan.outcome(0), RunStatus::Completed);
        assert_eq!(Imagescan.outcome(2), RunStatus::Findings);
        assert_eq!(Imagescan.outcome(1), RunStatus::Failed);
        assert_eq!(Imagescan.outcome(143), RunStatus::Failed);
    }
}

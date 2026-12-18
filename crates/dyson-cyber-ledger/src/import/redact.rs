//! What of a tool call's arguments and result reaches the ledger.
//!
//! The control is the per-tool allowlist of argument names: only named
//! arguments of known tools are copied, each value cut to 256 characters;
//! unknown tools get their argument names only and `withheld`. URLs lose
//! their user info, query and fragment. Pattern-based secret scrubbing
//! runs over every copied value and every result excerpt as a second
//! check; it is not the control.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value};

/// Characters of an argument value kept.
pub const VALUE_CHARS: usize = 256;
/// Characters of a result excerpt kept.
pub const EXCERPT_CHARS: usize = 512;
const MAX_ARGUMENTS: usize = 32;

/// Allowlisted argument names per `(source, tool)`.
const ALLOWLIST: &[(&str, &str, &[&str])] = &[
    // Glitch's parent agent (crates/glitch/src/tools/*.rs `agent_tool`,
    // agent/tools.rs).
    (
        "glitch",
        "strix_scan",
        &["target", "mode", "mantis_run", "retest_run", "finding"],
    ),
    ("glitch", "api_test", &["target", "mode"]),
    ("glitch", "mantis_review", &["repository", "branch", "mode"]),
    ("glitch", "source_scan", &["target", "branch", "mode"]),
    ("glitch", "openhack", &["target", "mode"]),
    ("glitch", "surface_map", &["target", "mode"]),
    ("glitch", "image_scan", &["target", "mode"]),
    ("glitch", "write_report", &["runs", "title"]),
    ("glitch", "list_runs", &["harness", "status", "limit"]),
    ("glitch", "read_run_report", &["run", "name", "offset"]),
    ("glitch", "read_run_output", &["run"]),
    // Strix's tools: names and the arguments that say what was touched,
    // never commands, bodies, headers or code.
    ("strix", "browser_action", &["action", "url"]),
    ("strix", "send_request", &["method", "url"]),
    ("strix", "repeat_request", &["request_id"]),
    ("strix", "list_requests", &["host", "method", "path"]),
    ("strix", "view_request", &["request_id", "part"]),
    ("strix", "web_search", &["query"]),
    ("strix", "str_replace_editor", &["command", "path"]),
    ("strix", "list_files", &["path"]),
    ("strix", "search_files", &["path", "regex"]),
    (
        "strix",
        "create_vulnerability_report",
        &["title", "severity", "target", "endpoint", "cwe"],
    ),
    ("strix", "create_agent", &["name"]),
    ("strix", "agent_finish", &["success"]),
    ("strix", "finish_scan", &["success"]),
    ("strix", "think", &[]),
    ("strix", "terminal_execute", &[]),
    ("strix", "python_action", &["action"]),
    ("strix", "mantis_scan", &["repository", "branch"]),
    ("strix", "mantis_status", &["scan_id"]),
    ("strix", "mantis_findings", &["scan_id"]),
];

/// The allowlist for a tool, or `None` for an unknown tool.
pub fn allowlist(source: &str, tool: &str) -> Option<&'static [&'static str]> {
    ALLOWLIST
        .iter()
        .find(|(s, t, _)| *s == source && *t == tool)
        .map(|(_, _, names)| *names)
}

static HEADER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?im)^(\s*(?:proxy-)?(?:authorization|cookie|set-cookie|x-api-key|x-auth-token|x-csrf-token)\s*:\s*).*$")
        .expect("valid regex")
});
static SCHEME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(bearer|basic|token)(\s+)[A-Za-z0-9._~+/=-]{6,}").expect("valid regex")
});
static KEYED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)(["']?[a-z0-9_.-]*(?:password|passwd|pwd|secret|token|api[_-]?key|access[_-]?key|session[_-]?id|sessionid|credential|private[_-]?key|cookie|auth)[a-z0-9_.-]*["']?\s*[:=]\s*["']?)([^"'\s&,;}]+)"#,
    )
    .expect("valid regex")
});
static SHAPED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"\b(?:sk-(?:live-|test-|proj-|ant-)?[A-Za-z0-9_-]{8,}|sk_(?:live|test)_[A-Za-z0-9]{8,}|rk_(?:live|test)_[A-Za-z0-9]{8,}|gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}|xox[abprs]-[A-Za-z0-9-]{10,}|(?:AKIA|ASIA)[A-Z0-9]{16}|AIza[0-9A-Za-z_-]{30,}|glpat-[A-Za-z0-9_-]{20,}|eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,})",
    )
    .expect("valid regex")
});
static PRIVATE_KEY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"-----BEGIN [A-Z ]*PRIVATE KEY-----(?s:.*?)(?:-----END [A-Z ]*PRIVATE KEY-----|$)")
        .expect("valid regex")
});
static USERINFO: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b([a-z][a-z0-9+.-]*://)[^/\s:@]+:[^/\s@]+@").expect("valid regex")
});

/// Replace what looks like a credential with `[redacted]`.
pub fn scrub(text: &str) -> String {
    let text = PRIVATE_KEY.replace_all(text, "[redacted private key]");
    let text = HEADER.replace_all(&text, "${1}[redacted]");
    let text = USERINFO.replace_all(&text, "${1}[redacted]@");
    let text = SCHEME.replace_all(&text, "${1}${2}[redacted]");
    let text = KEYED.replace_all(&text, "${1}[redacted]");
    SHAPED.replace_all(&text, "[redacted]").into_owned()
}

fn cut(text: &str, chars: usize) -> String {
    text.chars().take(chars).collect()
}

/// A URL keeps scheme, host and path only.
fn plain_url(text: &str) -> Option<String> {
    let url = url::Url::parse(text).ok()?;
    if !matches!(url.scheme(), "http" | "https" | "ws" | "wss") {
        return None;
    }
    let mut url = url;
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.set_query(None);
    url.set_fragment(None);
    Some(url.to_string())
}

fn value_text(value: &Value) -> Option<String> {
    let text = match value {
        Value::Null => return None,
        Value::String(text) => plain_url(text.trim()).unwrap_or_else(|| text.clone()),
        other => other.to_string(),
    };
    Some(cut(&scrub(&text), VALUE_CHARS))
}

fn name_ok(name: &str) -> bool {
    !name.is_empty() && name.len() <= 64 && !name.chars().any(char::is_control)
}

/// The arguments summary, `content_state` and withheld reason for a call.
pub fn arguments(
    source: &str,
    tool: &str,
    raw: Option<&Value>,
) -> (Map<String, Value>, &'static str, Option<&'static str>) {
    let object = raw.and_then(Value::as_object);
    let mut out = Map::new();
    match allowlist(source, tool) {
        Some(names) => {
            for name in names {
                if let Some(text) = object
                    .and_then(|object| object.get(*name))
                    .and_then(value_text)
                {
                    out.insert((*name).to_owned(), Value::String(text));
                }
            }
            (out, "summarised", None)
        }
        None => {
            for name in object
                .into_iter()
                .flat_map(|object| object.keys())
                .filter(|name| name_ok(name))
                .take(MAX_ARGUMENTS)
            {
                out.insert(name.clone(), Value::Null);
            }
            (
                out,
                "withheld",
                Some("arguments of a tool not on the allowlist are not copied"),
            )
        }
    }
}

/// Parse raw arguments text (as models produce it) into JSON.
pub fn parse_arguments(raw: Option<&str>) -> Option<Value> {
    raw.and_then(|text| serde_json::from_str::<Value>(text).ok())
}

/// A scrubbed excerpt. When the excerpt was cut from a longer result, its
/// last partial token is dropped so a credential split at the cut cannot
/// slip past the patterns.
pub fn excerpt(text: &str, truncated: bool) -> String {
    let mut text = cut(text, EXCERPT_CHARS);
    if truncated || text.chars().count() < text.len() && text.chars().count() == EXCERPT_CHARS {
        if let Some(index) = text.rfind(char::is_whitespace) {
            text.truncate(index);
        } else {
            text.clear();
        }
        text.push_str(" …");
    }
    scrub(&text)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn credentials_are_scrubbed() {
        let text = "Authorization: Bearer abcdefghijkl\nSet-Cookie: session=SECRETCOOKIE; Path=/\n\
                    password=hunter2xyz api_key: \"K3Y-VALUE\" AKIAIOSFODNN7EXAMPLE ghp_0123456789abcdefghij0123 \
                    https://user:pa55@host.example/x token abcdefgh123";
        let out = scrub(text);
        for secret in [
            "abcdefghijkl",
            "SECRETCOOKIE",
            "hunter2xyz",
            "K3Y-VALUE",
            "AKIAIOSFODNN7EXAMPLE",
            "ghp_0123",
            "pa55",
            "abcdefgh123",
        ] {
            assert!(!out.contains(secret), "{secret} in {out}");
        }
        assert!(out.contains("host.example/x"));
    }

    #[test]
    fn arguments_follow_the_allowlist() {
        let (args, state, _) = arguments(
            "strix",
            "send_request",
            Some(
                &json!({"method": "GET", "url": "https://u:p@shop.example.com/a?api_key=SECRET#x", "headers": {"Cookie": "s=1"}, "body": "x"}),
            ),
        );
        assert_eq!(state, "summarised");
        assert_eq!(
            args,
            *json!({"method": "GET", "url": "https://shop.example.com/a"})
                .as_object()
                .unwrap()
        );
        let (args, state, reason) = arguments(
            "mantis",
            "read_file",
            Some(&json!({"path": "/etc/passwd", "token": "x"})),
        );
        assert_eq!(state, "withheld");
        assert!(reason.is_some());
        assert!(args.values().all(Value::is_null));
        assert_eq!(args.len(), 2);
        let (args, _, _) = arguments(
            "glitch",
            "strix_scan",
            Some(&json!({"target": "x".repeat(400), "instruction": "do it"})),
        );
        assert_eq!(args["target"].as_str().unwrap().len(), 256);
        assert!(args.get("instruction").is_none());
        let (args, state, _) = arguments(
            "glitch",
            "openhack",
            Some(&json!({"target": "./app", "mode": "standard", "instruction": "focus notes"})),
        );
        assert_eq!(state, "summarised");
        assert_eq!(
            args,
            *json!({"target": "./app", "mode": "standard"})
                .as_object()
                .unwrap()
        );
    }

    #[test]
    fn a_cut_excerpt_drops_its_partial_last_token() {
        let text = format!("{} AKIAIOSFODNN7EXAMPLE", "a ".repeat(250));
        let out = excerpt(&text, true);
        assert!(!out.contains("AKIA"));
    }
}

//! The engagement boundary every tool that touches a live host requires:
//! who authorized the test, the program's rules, one exact in-scope host,
//! a request rate and a time limit. A person fills it in on the tool's
//! form; the parent agent can never supply one, so its request waits for
//! the operator's boundary for that host ([`granted`]).
//!
//! Glitch enforces the time limit (`max_duration_minutes`, read by
//! `runs::Runs::start`) and the exact host; the rate and the exclusions
//! are passed to the tool, which must honour them itself.
//!
//! Every live host also passes the one address policy ([`super::address`]):
//! a public name or a globally routable address, never loopback, private,
//! link-local or a cluster/internal name. [`web_url`] and
//! [`boundary_for_host`] apply it, so no live-host tool can skip it.

use serde_json::{Value, json};
use url::Url;

use super::{Approval, Hold, SessionGrants, address};

/// A live target: an http(s) URL with a public host (the address policy),
/// no credentials, no fragment, and a raw authority that agrees with the
/// parsed host/port so RFC 3986 and WHATWG parsers cannot disagree.
pub(crate) fn web_url(target: &str) -> Result<Url, String> {
    if target
        .chars()
        .any(|c| c == '\\' || c.is_whitespace() || c.is_control())
    {
        return Err(
            "Target URL must not contain backslashes, whitespace, or control characters".into(),
        );
    }
    let url = Url::parse(target).map_err(|_| "Enter a valid HTTP(S) target URL")?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err("Web scans require an HTTP(S) target URL".into());
    }
    if url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err(
            "Target URL needs a host and must not contain credentials or a fragment".into(),
        );
    }
    let Some((_, after_scheme)) = target.split_once("://") else {
        return Err("Web scans require an HTTP(S) target URL".into());
    };
    let raw_authority = after_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default();
    if raw_authority.is_empty() || raw_authority.contains(['@', '%']) {
        return Err(
            "Target URL authority must match its parsed host and optional port".into(),
        );
    }
    let (raw_host, raw_port) = if raw_authority.starts_with('[') {
        let Some(close) = raw_authority.find(']') else {
            return Err(
                "Target URL authority must match its parsed host and optional port".into(),
            );
        };
        let host_part = &raw_authority[..=close];
        let rest = &raw_authority[close + 1..];
        let port_part = if rest.is_empty() {
            None
        } else if let Some(p) = rest.strip_prefix(':') {
            Some(p)
        } else {
            return Err(
                "Target URL authority must match its parsed host and optional port".into(),
            );
        };
        (host_part, port_part)
    } else if let Some((h, p)) = raw_authority.split_once(':') {
        (h, Some(p))
    } else {
        (raw_authority, None)
    };
    let port_matches = match raw_port {
        None => url.port().is_none(),
        Some(p) => {
            !p.is_empty()
                && !p.starts_with('0')
                && p.bytes().all(|b| b.is_ascii_digit())
                && p.parse::<u16>()
                    .ok()
                    .is_some_and(|n| url.port() == Some(n) || url.port_or_known_default() == Some(n))
        }
    };
    let parsed_host = url.host_str().unwrap_or_default();
    let host_matches = if raw_host.is_ascii() {
        raw_host.eq_ignore_ascii_case(parsed_host)
    } else {
        // IDN host (e.g. `bücher.example`): allow only when the raw host
        // parses directly as the same canonical domain with no extra syntax.
        matches!(
            url::Host::parse(raw_host),
            Ok(url::Host::Domain(ref normalized)) if normalized.eq_ignore_ascii_case(parsed_host)
        )
    };
    if !port_matches || !host_matches {
        return Err(
            "Target URL authority must match its parsed host and optional port".into(),
        );
    }
    if let Some(host) = url.host() {
        address::check(&host)?;
    }
    Ok(url)
}

/// The exact lowercase host of a live web target as `launch` will read it,
/// for an agent's request; anything `launch` would refuse is
/// [`Hold::Refused`] here, so the operator is never asked to authorize a
/// host the tool cannot test.
pub(crate) fn agent_host(target: &str) -> Result<String, Hold> {
    let url = web_url(target).map_err(Hold::Refused)?;
    Ok(url.host_str().unwrap_or_default().to_ascii_lowercase())
}

/// `request["engagement"]`, validated and normalized, for a test of
/// `url`'s exact host.
pub(crate) fn boundary(request: &Value, url: &Url) -> Result<Value, String> {
    boundary_for_host(request, url.host_str().unwrap_or_default())
}

/// As [`boundary`], for a tool whose target is a bare host name.
pub fn boundary_for_host(request: &Value, target_host: &str) -> Result<Value, String> {
    let boundary = request
        .get("engagement")
        .and_then(Value::as_object)
        .ok_or("Web scans require an engagement preflight")?;
    let required = |name: &str, max: usize| -> Result<String, String> {
        let value = boundary
            .get(name)
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if value.is_empty() || value.chars().count() > max {
            return Err(format!(
                "Engagement {name} is required (maximum {max} characters)"
            ));
        }
        Ok(value.to_owned())
    };
    let authorization = required("authorization", 2000)?;
    let rules = required("rules_of_engagement", 4000)?;
    let exclusions = required("exclusions", 2000)?;
    let stop_conditions = required("stop_conditions", 2000)?;
    let host = required("in_scope_host", 253)?;
    if target_host.is_empty() || !host.eq_ignore_ascii_case(target_host) {
        return Err("The target host must exactly match the in-scope host".into());
    }
    address::check_text(target_host)?;
    let rate = boundary
        .get("max_requests_per_second")
        .and_then(Value::as_f64)
        .filter(|rate| rate.is_finite() && *rate >= 0.001 && *rate <= 10.0)
        .ok_or("Set a request rate between 0.001 and 10 per second")?;
    let max_duration_minutes = boundary
        .get("max_duration_minutes")
        .and_then(Value::as_u64)
        .filter(|minutes| (1..=120).contains(minutes))
        .ok_or("Set a live scan time limit between 1 and 120 minutes")?;
    if boundary.get("automated_testing_allowed") != Some(&Value::Bool(true)) {
        return Err("Confirm that the program permits automated testing".into());
    }
    Ok(json!({
        "authorization": authorization,
        "rules_of_engagement": rules,
        "exclusions": exclusions,
        "stop_conditions": stop_conditions,
        "in_scope_host": target_host.to_ascii_lowercase(),
        "max_requests_per_second": rate,
        "max_duration_minutes": max_duration_minutes,
        "automated_testing_allowed": true,
    }))
}

/// An agent's request for a live test of `host` (exact, lowercase): gets
/// the boundary the operator confirmed for that host in this session, or
/// waits for one. The caller has already dropped any `engagement` the
/// model sent.
pub(crate) fn granted(
    mut request: Value,
    session: &SessionGrants,
    host: String,
    target: String,
) -> Result<Value, Hold> {
    match session.boundaries.get(&host) {
        Some(boundary) => {
            request["engagement"] = boundary.clone();
            Ok(request)
        }
        None => Err(Hold::Approval(Approval::EngagementBoundary {
            host,
            target,
        })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn boundary(host: &str) -> Value {
        json!({"engagement": {
            "authorization": "Example program", "rules_of_engagement": "Automated testing allowed",
            "exclusions": "None", "stop_conditions": "Stop on instability", "in_scope_host": host,
            "max_requests_per_second": 1.0, "max_duration_minutes": 10, "automated_testing_allowed": true
        }})
    }

    #[test]
    fn live_targets_follow_the_address_policy() {
        assert!(web_url("https://app.example.test/x").is_ok());
        for target in [
            "http://2130706433/",
            "http://0x7f.1/",
            "http://[::ffff:10.0.0.1]/",
            "http://169.254.169.254/latest/meta-data/",
            "http://kubernetes.default.svc/",
            "http://host.docker.internal:6080/api/terminals",
            "http://localhost:9000/",
            "http://glitch/",
        ] {
            assert!(web_url(target).is_err(), "{target}");
            assert!(
                matches!(agent_host(target), Err(Hold::Refused(_))),
                "{target}"
            );
        }
        assert_eq!(
            agent_host("https://App.Example.test/x"),
            Ok("app.example.test".to_owned())
        );
        assert!(boundary_for_host(&boundary("app.example.test"), "app.example.test").is_ok());
        for host in ["10.0.0.1", "localhost", "svc.cluster.local", "100.64.1.1"] {
            assert!(boundary_for_host(&boundary(host), host).is_err(), "{host}");
        }
    }

    #[test]
    fn parser_confusion_and_non_canonical_authorities_are_refused() {
        // Regression for security review finding #60: WHATWG (`url` crate) vs
        // RFC 3986 (Python `urlsplit`, `curl`) authority disagreements.
        for bad in [
            r"https://app.example.com\@other.example.net/",
            r"https://app.example.com\path",
            "https://app.example.com\t@other.example.net/",
            "https://app.example.com\n/path",
            "https://@app.example.com/",
            "https://app.example.com:/",
            "https:app.example.com/path",
            "https://app.example.com%2e/",
            "https://134744072/", // integer IPv4 (8.8.8.8) -> raw authority != parsed host
            "https://app.example.com:0443/",
            "https://app.example.com\u{ff20}other.example.net/",
        ] {
            assert!(web_url(bad).is_err(), "must reject {bad:?}");
            assert!(
                matches!(agent_host(bad), Err(Hold::Refused(_))),
                "agent_host must refuse {bad:?}"
            );
        }

        // Valid canonical targets (bare host, uppercase host, IDN host, explicit port,
        // explicit default port, IPv6 literal) remain accepted.
        for good in [
            "https://app.example.test",
            "https://App.Example.test/x?a=1",
            "https://bücher.example/",
            "https://app.example.test:8443/api",
            "https://app.example.test:443/api",
            "http://app.example.test:80/api",
            "https://[2606:2800:220:1:248:1893:25c8:1946]/",
            "https://[2606:2800:220:1:248:1893:25c8:1946]:8443/x",
        ] {
            assert!(web_url(good).is_ok(), "must accept {good:?}");
        }
    }
}

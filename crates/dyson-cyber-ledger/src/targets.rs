//! Target identity, normalisation and seeding from runs.
//!
//! A target's canonical key is its type plus normalised value. The key joins
//! the same target across one user's investigations without merging their
//! evidence; it never crosses users (every index row carries the user key).

use std::fmt;
use std::net::IpAddr;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Forges whose `owner/name` URLs seed a repository rather than a site.
pub const KNOWN_FORGES: [&str; 3] = ["github.com", "gitlab.com", "bitbucket.org"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetType {
    Site,
    Domain,
    Repository,
    Product,
}

impl TargetType {
    pub const ALL: [TargetType; 4] = [Self::Site, Self::Domain, Self::Repository, Self::Product];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Site => "site",
            Self::Domain => "domain",
            Self::Repository => "repository",
            Self::Product => "product",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.as_str() == text)
    }
}

/// `type` plus canonical value: the join key.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct TargetKey {
    #[serde(rename = "type")]
    pub kind: TargetType,
    pub value: String,
}

impl TargetKey {
    pub fn new(kind: TargetType, value: impl Into<String>) -> Self {
        Self {
            kind,
            value: value.into(),
        }
    }
}

impl fmt::Display for TargetKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.kind.as_str(), self.value)
    }
}

/// Normalise `input` as a target of `kind`. Returns the canonical value.
///
/// - `site`: one exact hostname, URL-parsed, lowercased, trailing dot
///   removed, IDNA to ASCII, no port. IP literals are kept as written.
/// - `domain`: a host name normalised as a site's; never an IP.
/// - `repository`: `forge/owner/name`, lowercased, from a URL or a bare
///   `forge/owner/name`; a `.git` suffix, branch and deeper path are dropped.
/// - `product`: lowercased, whitespace collapsed; no `/`.
pub fn normalise(kind: TargetType, input: &str) -> Result<String, String> {
    match kind {
        TargetType::Site => site(input),
        TargetType::Domain => domain(input),
        TargetType::Repository => repository(input),
        TargetType::Product => product(input),
    }
}

/// The authority's host from a URL or a bare host, port and userinfo dropped.
fn raw_host(input: &str) -> Result<String, String> {
    let input = input.trim();
    if input.is_empty() || input.len() > 2048 || input.chars().any(char::is_control) {
        return Err("A target is required".into());
    }
    let rest = match input.split_once("://") {
        Some((scheme, rest)) => {
            let scheme = scheme.to_ascii_lowercase();
            if scheme != "http" && scheme != "https" {
                return Err("Only http and https URLs name a site".into());
            }
            rest
        }
        None => input,
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let authority = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    let host = if let Some(bracketed) = authority.strip_prefix('[') {
        bracketed
            .split_once(']')
            .map(|(host, _)| host)
            .ok_or("Unclosed IPv6 literal")?
    } else {
        // An unbracketed IPv6 literal (bare input) has several colons.
        if authority.matches(':').count() > 1 {
            authority
        } else {
            authority.split(':').next().unwrap_or_default()
        }
    };
    if host.is_empty() {
        return Err("The target needs a host".into());
    }
    Ok(host.to_owned())
}

fn host(input: &str, allow_ip: bool) -> Result<String, String> {
    let raw = raw_host(input)?;
    if raw.parse::<IpAddr>().is_ok() {
        return if allow_ip {
            Ok(raw.to_ascii_lowercase())
        } else {
            Err("A domain is a name, not an address".into())
        };
    }
    let trimmed = raw.strip_suffix('.').unwrap_or(&raw);
    match url::Host::parse(trimmed).map_err(|_| "Not a host name".to_owned())? {
        url::Host::Domain(name) if !name.is_empty() && !name.ends_with('.') => {
            Ok(name.to_ascii_lowercase())
        }
        url::Host::Domain(_) => Err("Not a host name".into()),
        // A non-canonical IPv4 spelling (`0x7f.1`): kept as written.
        url::Host::Ipv4(_) | url::Host::Ipv6(_) if allow_ip => Ok(trimmed.to_ascii_lowercase()),
        url::Host::Ipv4(_) | url::Host::Ipv6(_) => Err("A domain is a name, not an address".into()),
    }
}

fn site(input: &str) -> Result<String, String> {
    host(input, true)
}

fn domain(input: &str) -> Result<String, String> {
    if input.contains("://") {
        return Err("A domain is a name such as example.com, not a URL".into());
    }
    host(input, false)
}

fn repository(input: &str) -> Result<String, String> {
    let input = input.trim();
    let lower = input.to_ascii_lowercase();
    let without_scheme = lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("http://"))
        .unwrap_or(&lower);
    if without_scheme.contains("://") {
        return Err("Only http and https repository URLs are understood".into());
    }
    let path = without_scheme.split(['?', '#']).next().unwrap_or_default();
    let mut parts = path.split('/').filter(|part| !part.is_empty());
    let (Some(forge), Some(owner), Some(name)) = (parts.next(), parts.next(), parts.next()) else {
        return Err("A repository is forge/owner/name".into());
    };
    let forge = host(forge, false)?;
    let name = name.split('@').next().unwrap_or_default();
    let name = name.strip_suffix(".git").unwrap_or(name);
    let part_ok = |part: &str| {
        !part.is_empty()
            && part.len() <= 100
            && part != "."
            && part != ".."
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    if !part_ok(owner) || !part_ok(name) {
        return Err("A repository is forge/owner/name".into());
    }
    Ok(format!("{forge}/{owner}/{name}"))
}

fn collapse(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn product(input: &str) -> Result<String, String> {
    let name = collapse(input);
    if name.is_empty()
        || name.len() > 200
        || name.contains('/')
        || name.chars().any(char::is_control)
    {
        return Err("A product is a name of up to 200 characters without /".into());
    }
    Ok(name)
}

/// A product's canonical value: `vendor/name`, or `name` with no vendor.
pub fn product_value(vendor: Option<&str>, name: &str) -> Result<String, String> {
    let name = product(name)?;
    match vendor.map(str::trim).filter(|vendor| !vendor.is_empty()) {
        Some(vendor) => Ok(format!("{}/{name}", product(vendor)?)),
        None => Ok(name),
    }
}

/// Tag attributes: never part of identity.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagAttrs {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
}

/// A direct identity seeded from a run record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Seed {
    pub key: TargetKey,
    /// What the run record said, for display.
    pub display: String,
    pub attrs: TagAttrs,
}

/// A plain description of a run, as `run.json` records it.
#[derive(Debug, Clone, Copy)]
pub struct RunDescription<'a> {
    /// The harness ID (`strix`, `apitest`, `mantis`, `sourcescan`,
    /// `openhack`, `surface`, `report`, `imagescan`).
    pub harness: &'a str,
    pub target: &'a str,
    pub params: &'a Value,
}

fn is_local(target: &str) -> bool {
    ["./", "../", "/"]
        .iter()
        .any(|prefix| target.starts_with(prefix))
}

fn text<'a>(params: &'a Value, key: &str) -> Option<&'a str> {
    params
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty() && value.len() <= 256)
}

/// A web URL: a repository on a known forge with an `owner/name` path,
/// otherwise the site of its host.
fn web_seed(target: &str) -> Option<Seed> {
    let host = site(target).ok()?;
    if KNOWN_FORGES.contains(&host.as_str())
        && let Ok(value) = repository(target)
    {
        return Some(Seed {
            key: TargetKey::new(TargetType::Repository, value),
            display: target.to_owned(),
            attrs: TagAttrs::default(),
        });
    }
    Some(Seed {
        key: TargetKey::new(TargetType::Site, host),
        display: target.to_owned(),
        attrs: TagAttrs::default(),
    })
}

/// The direct identities a run seeds (the design's seeding table). Local
/// paths, reports, image scans and unknown harnesses seed nothing.
pub fn seed_run(run: &RunDescription<'_>) -> Vec<Seed> {
    let target = run.target.trim();
    match run.harness {
        "strix" | "apitest" => {
            if is_local(target) || !target.contains("://") {
                return Vec::new();
            }
            web_seed(target).into_iter().collect()
        }
        "mantis" | "sourcescan" => {
            if is_local(target) {
                return Vec::new();
            }
            let Some(url) = text(run.params, "repository") else {
                return Vec::new();
            };
            let Ok(value) = repository(url) else {
                return Vec::new();
            };
            let attrs = TagAttrs {
                version: None,
                branch: text(run.params, "branch").map(str::to_owned),
                commit: text(run.params, "commit").map(str::to_owned),
            };
            vec![Seed {
                key: TargetKey::new(TargetType::Repository, value),
                display: target.to_owned(),
                attrs,
            }]
        }
        "surface" => {
            // Probe mode carries an engagement boundary: one exact host.
            // Passive mapping names a domain. See DESIGN-NOTES.md.
            let probe = run.params.get("engagement").is_some_and(Value::is_object);
            let seed = if probe {
                site(target)
                    .ok()
                    .map(|value| TargetKey::new(TargetType::Site, value))
            } else {
                domain(target)
                    .ok()
                    .map(|value| TargetKey::new(TargetType::Domain, value))
            };
            seed.map(|key| Seed {
                key,
                display: target.to_owned(),
                attrs: TagAttrs::default(),
            })
            .into_iter()
            .collect()
        }
        _ => Vec::new(),
    }
}

/// A Strix run started from a Mantis run (`params.mantis_run`) proposes a
/// `source_repository` relation from the Strix run's site to the Mantis
/// run's repository. Proposed only: for agent-started runs the model chose
/// both arguments. Returns `(from, to)`.
pub fn handoff_proposal(
    strix: &RunDescription<'_>,
    mantis: &RunDescription<'_>,
) -> Option<(Seed, Seed)> {
    if strix.harness != "strix" || mantis.harness != "mantis" {
        return None;
    }
    let from = seed_run(strix).into_iter().next()?;
    let to = seed_run(mantis).into_iter().next()?;
    (from.key.kind == TargetType::Site && to.key.kind == TargetType::Repository)
        .then_some((from, to))
}

/// Relations between targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Relation {
    /// site to product, with optional version.
    UsesProduct,
    /// site or product to repository.
    SourceRepository,
    /// site to site, symmetric.
    SameSite,
    /// anything, symmetric.
    RelatedTo,
}

impl Relation {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::UsesProduct => "uses_product",
            Self::SourceRepository => "source_repository",
            Self::SameSite => "same_site",
            Self::RelatedTo => "related_to",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        [
            Self::UsesProduct,
            Self::SourceRepository,
            Self::SameSite,
            Self::RelatedTo,
        ]
        .into_iter()
        .find(|relation| relation.as_str() == text)
    }

    pub fn symmetric(self) -> bool {
        matches!(self, Self::SameSite | Self::RelatedTo)
    }

    /// Whether the relation may join these endpoint types.
    pub fn allows(self, from: TargetType, to: TargetType) -> bool {
        match self {
            Self::UsesProduct => from == TargetType::Site && to == TargetType::Product,
            Self::SourceRepository => {
                matches!(from, TargetType::Site | TargetType::Product)
                    && to == TargetType::Repository
            }
            Self::SameSite => from == TargetType::Site && to == TargetType::Site,
            Self::RelatedTo => true,
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn site_normalisation_table() {
        let ok = |input: &str, expected: &str| {
            assert_eq!(site(input).as_deref(), Ok(expected), "{input}");
        };
        ok("Example.COM", "example.com");
        ok("https://Example.com./path?q=1", "example.com");
        ok("example.com.", "example.com");
        ok("https://example.com:8443/", "example.com");
        ok("http://user:pw@example.com:80/x", "example.com");
        ok("https://www.example.com", "www.example.com");
        ok("https://bücher.example/", "xn--bcher-kva.example");
        ok("BÜCHER.example", "xn--bcher-kva.example");
        ok("https://10.0.0.1:8080/", "10.0.0.1");
        ok("http://[2001:DB8::1]:8080/", "2001:db8::1");
        assert_ne!(site("www.example.com"), site("example.com"));
        assert!(site("ftp://example.com").is_err());
        assert!(site("").is_err());
        assert!(site("https:///nohost").is_err());
    }

    #[test]
    fn domains_repositories_and_products() {
        assert_eq!(domain("Example.com.").as_deref(), Ok("example.com"));
        assert!(domain("https://example.com").is_err());
        assert!(domain("10.0.0.1").is_err());
        assert_eq!(
            repository("https://GitHub.com/WordPress/WordPress.git").as_deref(),
            Ok("github.com/wordpress/wordpress")
        );
        assert_eq!(
            repository("https://github.com/o/n/tree/main/src").as_deref(),
            Ok("github.com/o/n")
        );
        assert_eq!(
            repository("gitlab.com/o/n@main").as_deref(),
            Ok("gitlab.com/o/n")
        );
        assert!(repository("wordpress/wordpress").is_err());
        assert!(repository("ssh://github.com/o/n").is_err());
        assert_eq!(product("  Word\tPress  ").as_deref(), Ok("word press"));
        assert_eq!(
            product_value(Some("Automattic"), "WordPress").as_deref(),
            Ok("automattic/wordpress")
        );
        assert!(product("a/b").is_err());
    }

    fn seeds(harness: &str, target: &str, params: Value) -> Vec<TargetKey> {
        seed_run(&RunDescription {
            harness,
            target,
            params: &params,
        })
        .into_iter()
        .map(|seed| seed.key)
        .collect()
    }

    #[test]
    fn seeding_table() {
        assert_eq!(
            seeds("strix", "https://App.Example.com:8443/login", json!({})),
            [TargetKey::new(TargetType::Site, "app.example.com")]
        );
        assert_eq!(
            seeds("apitest", "https://api.example.com/v1", json!({})),
            [TargetKey::new(TargetType::Site, "api.example.com")]
        );
        // The forge rule: a Strix target on github.com is a repository.
        assert_eq!(
            seeds("strix", "https://github.com/google/mantis", json!({})),
            [TargetKey::new(
                TargetType::Repository,
                "github.com/google/mantis"
            )]
        );
        // github.com with no owner/name is a site like any other.
        assert_eq!(
            seeds("strix", "https://github.com/", json!({})),
            [TargetKey::new(TargetType::Site, "github.com")]
        );
        // Local paths seed nothing.
        assert!(seeds("strix", "./repo", json!({})).is_empty());
        assert!(seeds("strix", "/workspace/src", json!({})).is_empty());
        assert!(seeds("sourcescan", "./checkout", json!({"target": "./checkout"})).is_empty());
        assert!(seeds("openhack", "./app", json!({"target": "./app"})).is_empty());
        let mantis = seed_run(&RunDescription {
            harness: "mantis",
            target: "WordPress/WordPress@trunk",
            params: &json!({"repository": "https://github.com/WordPress/WordPress", "branch": "trunk"}),
        });
        assert_eq!(mantis.len(), 1);
        assert_eq!(
            mantis[0].key,
            TargetKey::new(TargetType::Repository, "github.com/wordpress/wordpress")
        );
        assert_eq!(mantis[0].attrs.branch.as_deref(), Some("trunk"));
        assert_eq!(
            seeds(
                "surface",
                "Example.com",
                json!({"max_duration_minutes": 30})
            ),
            [TargetKey::new(TargetType::Domain, "example.com")]
        );
        assert_eq!(
            seeds(
                "surface",
                "https://app.example.com:8443/",
                json!({"engagement": {"in_scope_host": "app.example.com"}})
            ),
            [TargetKey::new(TargetType::Site, "app.example.com")]
        );
        assert!(seeds("report", "0123", json!({})).is_empty());
        assert!(seeds("imagescan", "nginx:latest", json!({})).is_empty());
    }

    #[test]
    fn a_mantis_handoff_is_a_site_to_repository_proposal() {
        let strix_params = json!({"mantis_run": "0123456789abcdef0123456789abcdef"});
        let mantis_params = json!({"repository": "https://github.com/o/n", "branch": "main"});
        let (from, to) = handoff_proposal(
            &RunDescription {
                harness: "strix",
                target: "https://shop.example.com",
                params: &strix_params,
            },
            &RunDescription {
                harness: "mantis",
                target: "o/n@main",
                params: &mantis_params,
            },
        )
        .unwrap();
        assert_eq!(
            from.key,
            TargetKey::new(TargetType::Site, "shop.example.com")
        );
        assert_eq!(
            to.key,
            TargetKey::new(TargetType::Repository, "github.com/o/n")
        );
    }

    #[test]
    fn relation_endpoint_types() {
        assert!(Relation::UsesProduct.allows(TargetType::Site, TargetType::Product));
        assert!(!Relation::UsesProduct.allows(TargetType::Product, TargetType::Site));
        assert!(Relation::SourceRepository.allows(TargetType::Product, TargetType::Repository));
        assert!(!Relation::SameSite.allows(TargetType::Site, TargetType::Domain));
    }
}

// ===========================================================================
// OidcAuth — JWT-verifying inbound auth for the HTTP controller.
//
// What this does: the dyson HTTP controller is the *relying party*.  It
// consumes bearer JWTs minted by an external OpenID Connect provider
// (Okta, Auth0, Entra ID, Keycloak, Authentik, a home-lab dex instance)
// and validates them on every `/api/*` request.  On 401 the response
// includes a `WWW-Authenticate` header pointing at the provider's
// `/.well-known/openid-configuration` so any sufficiently clever client
// — the web UI, a CLI, a reverse proxy — can discover the authorization
// endpoint and start an auth code flow on its own.
//
// What this does NOT do: originate the flow.  This module never sends a
// user to `/authorize`, never handles a callback, never mints a token.
// The browser / operator does the auth code + PKCE dance against the
// provider directly; dyson just checks the signature, `iss`, `aud`,
// `exp`, `nbf`, and any required scopes.  That choice keeps the dyson
// side stateless — no session cookie, no server-side cache of per-user
// tokens, no OIDC client secret to rotate.
//
// Why JWKS instead of the /userinfo introspection endpoint?  Latency.
// JWKS fetches amortise across requests (one refresh per TTL, n=1 HTTP
// call per rotation); introspection is n=1 call per `/api/*` request
// and puts the provider on the critical path of every SSE frame emit.
// We refresh the keys lazily with a short-circuit on `kid` cache hit.
//
// Reuse vs the MCP OAuth client: there IS an `auth/oauth.rs` in this
// repo, but it's the other direction — it implements the OAuth client
// that dyson's MCP skill uses to authenticate against REMOTE MCP
// servers.  The metadata-discovery pattern and HTTP client setup
// carries over in shape, but the two modules share no types: server-
// side JWT verification needs the JWK set and an `Algorithm` matrix,
// neither of which the client-side refresh-token path cares about.
// ===========================================================================

use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use jsonwebtoken::{Algorithm, DecodingKey, Validation};
use serde::Deserialize;
use tokio::sync::RwLock;

use dyson_common::oidc::{Jwk, JwkSet, decoding_key_from_jwk};

use crate::auth::{Auth, AuthInfo};
use dyson_core::error::{DysonError, Result};

/// How long a fetched key set is used before it is fetched again.  This
/// bounds how long a key the provider has withdrawn keeps verifying.
const MIN_JWKS_REFRESH: Duration = Duration::from_secs(300);

/// Minimum gap between fetches once a set is cached, for an unknown `kid`
/// and for a provider that fails.  The `kid` comes from an unauthenticated
/// token header, so without a floor every request carrying a made-up one
/// costs an outbound JWKS fetch.  Shorter than `MIN_JWKS_REFRESH` so a token
/// signed with a freshly rotated key is accepted within half a minute.
const MIN_JWKS_RETRY: Duration = Duration::from_secs(30);

/// How long an old key set stays in use while the provider cannot be
/// reached, so an outage there does not sign everybody out.
const MAX_STALE_JWKS: Duration = Duration::from_secs(24 * 60 * 60);

/// The shared client's own timeout is sized for LLM streaming.
const JWKS_FETCH_TIMEOUT: Duration = Duration::from_secs(10);

/// OpenID Connect Provider Configuration — the subset we consume from
/// `<issuer>/.well-known/openid-configuration`.  The spec ships many
/// more fields; we deserialize defensively and ignore anything we
/// don't use.
#[derive(Debug, Clone, Deserialize)]
pub struct OidcConfig {
    pub issuer: String,
    pub authorization_endpoint: String,
    pub jwks_uri: String,
    #[serde(default)]
    pub token_endpoint: Option<String>,
    #[serde(default)]
    pub userinfo_endpoint: Option<String>,
}

struct JwksCache {
    /// Most recently fetched set.  Replaced wholesale on refresh —
    /// partial updates would force per-key ordering semantics the spec
    /// doesn't define.
    jwks: JwkSet,
    fetched_at: Instant,
}

/// OIDC inbound auth.  Holds the discovered provider config + a
/// lazily-populated JWKS cache, plus the audience / issuer / required-
/// scope policy the operator configured.
pub struct OidcAuth {
    config: OidcConfig,
    /// Expected `aud` claim.  An IdP typically issues tokens scoped to
    /// a specific client_id; accepting any `aud` would let a token
    /// minted for one relying party authorize against dyson too.
    audience: String,
    /// Required `iss` claim — must match the discovered `config.issuer`
    /// exactly.  Stored separately so tests can swap the expected value.
    expected_issuer: String,
    /// Optional: list of scopes that must all appear in the space-
    /// separated `scope` claim.  Most operators will leave this empty
    /// and trust the audience check; enterprises that issue one `aud`
    /// across many apps can require `dyson:api` here.
    required_scopes: Vec<String>,
    /// Optional: lock the instance to a single user.  When set, only
    /// tokens whose `sub` claim matches are accepted — every other
    /// validation step still runs.  The audience check protects
    /// against a token issued for a different relying party; this
    /// extra gate covers the case where multiple humans share one
    /// `aud` (an enterprise OIDC client_id) but only one should be
    /// able to operate this dyson instance.  Unset → any valid token
    /// authenticates.
    pub(crate) allowed_sub: Option<String>,
    /// Accepted signing algorithms.  Defaults to `[RS256]` — the OIDC
    /// majority default.  We never default to `HS256` to avoid the
    /// classic "jwt alg: none / hs256 with public key as secret" trap.
    algorithms: Vec<Algorithm>,
    jwks: Arc<RwLock<Option<JwksCache>>>,
    /// When a cached set was last fetched again, successfully or not.
    /// Separate from `JwksCache::fetched_at` so a failing JWKS endpoint is
    /// throttled too, not retried on every request.
    last_refresh_attempt: std::sync::Mutex<Option<Instant>>,
    /// Held by the one request that is fetching the key set.
    fetch_gate: tokio::sync::Mutex<()>,
    http: reqwest::Client,
}

impl OidcAuth {
    /// Discover the provider config + build an auth guard.  Fetches
    /// `<issuer>/.well-known/openid-configuration` once at startup so
    /// a misconfigured issuer fails fast (same posture as the rest of
    /// `from_config`).  Does NOT pre-fetch JWKS — first request pays
    /// that hop so tests can drive construction without a live IdP.
    pub async fn discover(
        issuer: &str,
        audience: String,
        required_scopes: Vec<String>,
        algorithms: Option<Vec<Algorithm>>,
        allowed_sub: Option<String>,
    ) -> Result<Self> {
        validate_oidc_https_or_loopback(issuer, "oidc issuer")?;
        let http = crate::http::client().clone();
        let url = format!(
            "{}/.well-known/openid-configuration",
            issuer.trim_end_matches('/')
        );
        let resp = http
            .get(&url)
            .send()
            .await
            .map_err(|e| DysonError::Config(format!("oidc discovery failed for {url}: {e}")))?;
        if !resp.status().is_success() {
            return Err(DysonError::Config(format!(
                "oidc discovery {url} returned HTTP {}",
                resp.status()
            )));
        }
        let config: OidcConfig = resp
            .json()
            .await
            .map_err(|e| DysonError::Config(format!("oidc metadata parse failed: {e}")))?;
        validate_oidc_metadata_urls(&config)?;

        // Trust the discovered issuer, but cross-check: an IdP that
        // claims a different `iss` than we asked for is almost always
        // a misconfigured reverse proxy, and it would otherwise cause
        // mysterious 401s once tokens arrive.
        let expected_issuer = config.issuer.clone();
        if !issuer_matches(issuer, &expected_issuer) {
            return Err(DysonError::Config(format!(
                "oidc configured issuer {issuer:?} != discovered issuer {expected_issuer:?}"
            )));
        }

        Ok(Self {
            config,
            audience,
            expected_issuer,
            required_scopes,
            allowed_sub,
            algorithms: algorithms.unwrap_or_else(|| vec![Algorithm::RS256]),
            jwks: Arc::new(RwLock::new(None)),
            last_refresh_attempt: std::sync::Mutex::new(None),
            fetch_gate: tokio::sync::Mutex::new(()),
            http,
        })
    }

    /// The `sub` the controller is locked to, if any.  `None` →
    /// any valid token authenticates.  Surfaced so other auth-aware
    /// surfaces (e.g. the SSE ticket consumer) can perform the
    /// same identity gate.
    pub fn allowed_sub(&self) -> Option<&str> {
        self.allowed_sub.as_deref()
    }

    /// URL clients follow to start their own auth code flow.  Surfaces
    /// in the `WWW-Authenticate` header on a 401 so a smart client can
    /// discover the authorization endpoint without out-of-band config.
    pub fn authorization_endpoint(&self) -> &str {
        &self.config.authorization_endpoint
    }

    /// The `iss` we validate against — shown in error messages and on
    /// 401 so the browser / operator can tell which IdP the token
    /// needs to come from when they're juggling more than one.
    pub fn issuer(&self) -> &str {
        &self.expected_issuer
    }

    /// The `token_endpoint` from discovery — `None` if the provider
    /// doesn't advertise one (rare; some test/dummy IdPs omit it).
    /// The SPA needs this to exchange a code for an access token, but
    /// it's not load-bearing for the verification path.
    pub fn token_endpoint(&self) -> Option<&str> {
        self.config.token_endpoint.as_deref()
    }

    async fn jwks_age(&self) -> Option<Duration> {
        let guard = self.jwks.read().await;
        guard.as_ref().map(|cache| cache.fetched_at.elapsed())
    }

    /// Make sure a usable key set is cached.  A set older than
    /// `MIN_JWKS_REFRESH` is fetched again, so a key the provider withdrew
    /// stops verifying even when no token with a new `kid` ever arrives.
    /// While the provider is unreachable the old set stays in use, up to
    /// `MAX_STALE_JWKS`.
    async fn ensure_jwks(&self, need_refresh: bool) -> Result<()> {
        let age = self.jwks_age().await;
        if !need_refresh && age.is_some_and(|age| age < MIN_JWKS_REFRESH) {
            return Ok(());
        }
        // One fetch at a time.  A request that can still use the old set does
        // not wait for another's fetch, so a slow provider delays only one.
        let _gate = if !need_refresh && age.is_some_and(|age| age < MAX_STALE_JWKS) {
            match self.fetch_gate.try_lock() {
                Ok(gate) => gate,
                Err(_) => return Ok(()),
            }
        } else {
            self.fetch_gate.lock().await
        };
        // Whoever held the gate may have refreshed the set.
        let age = self.jwks_age().await;
        let usable = age.is_some_and(|age| age < MAX_STALE_JWKS);
        if let Some(age) = age {
            if !need_refresh && age < MIN_JWKS_REFRESH {
                return Ok(());
            }
            let mut last = match self.last_refresh_attempt.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            if age < MIN_JWKS_RETRY || last.is_some_and(|at| at.elapsed() < MIN_JWKS_RETRY) {
                return if usable {
                    Ok(())
                } else {
                    Err(DysonError::Config(
                        "jwks is out of date and the provider is unreachable".into(),
                    ))
                };
            }
            *last = Some(Instant::now());
        }
        match self.fetch_jwks().await {
            Ok(jwks) => {
                *self.jwks.write().await = Some(JwksCache {
                    jwks,
                    fetched_at: Instant::now(),
                });
                Ok(())
            }
            Err(error) if usable && !need_refresh => {
                tracing::warn!(%error, "jwks refresh failed; keeping the previous key set");
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    async fn fetch_jwks(&self) -> Result<JwkSet> {
        let resp = self
            .http
            .get(&self.config.jwks_uri)
            .timeout(JWKS_FETCH_TIMEOUT)
            .send()
            .await
            .map_err(|e| DysonError::Config(format!("jwks fetch failed: {e}")))?;
        if !resp.status().is_success() {
            return Err(DysonError::Config(format!(
                "jwks fetch {} returned HTTP {}",
                self.config.jwks_uri,
                resp.status()
            )));
        }
        resp.json()
            .await
            .map_err(|e| DysonError::Config(format!("jwks parse failed: {e}")))
    }

    fn find_key<'a>(jwks: &'a JwkSet, kid: &str) -> Option<&'a Jwk> {
        jwks.keys.iter().find(|k| k.kid == kid)
    }
}

#[async_trait]
impl Auth for OidcAuth {
    async fn validate_request(&self, headers: &hyper::HeaderMap) -> Result<AuthInfo> {
        let token = super::extract_bearer(headers)
            .ok_or_else(|| DysonError::Config("unauthorized".into()))?;

        let header = jsonwebtoken::decode_header(token)
            .map_err(|e| DysonError::Config(format!("jwt header decode: {e}")))?;

        // Guard against `alg: none` and any algorithm we didn't opt
        // into up front.  jsonwebtoken enforces this again inside
        // `decode`, but checking here gives a clearer error path and
        // avoids a pointless JWKS refresh for a token we'll reject.
        if !self.algorithms.contains(&header.alg) {
            return Err(DysonError::Config("unauthorized".into()));
        }

        let kid = header
            .kid
            .ok_or_else(|| DysonError::Config("unauthorized".into()))?;

        // First try the cached JWKS; on `kid` miss, refresh once (IdP
        // might have rotated).  The refresh itself is rate-limited by
        // `MIN_JWKS_RETRY`, so a stream of forged `kid`s costs at
        // most one provider fetch per window.
        self.ensure_jwks(false).await?;
        let mut decoding = self.decoding_key_for(&kid).await?;
        if decoding.is_none() {
            self.ensure_jwks(true).await?;
            decoding = self.decoding_key_for(&kid).await?;
        }
        let decoding = decoding.ok_or_else(|| DysonError::Config("unauthorized".into()))?;

        let mut validation = Validation::new(header.alg);
        validation.set_issuer(std::slice::from_ref(&self.expected_issuer));
        validation.set_audience(std::slice::from_ref(&self.audience));
        validation.validate_exp = true;
        validation.validate_nbf = true;

        #[derive(Deserialize)]
        struct Claims {
            sub: String,
            #[serde(default)]
            scope: Option<String>,
        }

        let data = jsonwebtoken::decode::<Claims>(token, &decoding, &validation)
            .map_err(|_| DysonError::Config("unauthorized".into()))?;

        if !self.required_scopes.is_empty() {
            let have: std::collections::HashSet<&str> = data
                .claims
                .scope
                .as_deref()
                .unwrap_or("")
                .split_ascii_whitespace()
                .collect();
            for want in &self.required_scopes {
                if !have.contains(want.as_str()) {
                    return Err(DysonError::Config("unauthorized".into()));
                }
            }
        }

        // Single-user lock: when `allowed_sub` is set, refuse any
        // token whose `sub` doesn't match.  Audience and signature
        // are already verified above; this is the additional gate.
        if let Some(allowed) = &self.allowed_sub
            && data.claims.sub != *allowed
        {
            return Err(DysonError::Config("unauthorized".into()));
        }

        let mut info = AuthInfo::new("oidc");
        info.metadata.insert("sub".into(), data.claims.sub);
        Ok(info)
    }
}

impl OidcAuth {
    async fn decoding_key_for(&self, kid: &str) -> Result<Option<DecodingKey>> {
        let guard = self.jwks.read().await;
        let cache = match guard.as_ref() {
            Some(c) => c,
            None => return Ok(None),
        };
        // A `kid` miss or a key whose material we can't construct both fall
        // through to the same caller path (refresh once, then 401) — the
        // shared `decoding_key_from_jwk` returns `None` for the latter, so a
        // partially-understood JWKS doesn't brick verification.
        Ok(Self::find_key(&cache.jwks, kid).and_then(decoding_key_from_jwk))
    }
}

/// Compare two issuer URLs after normalising trailing slashes.  An IdP
/// that advertises `https://id.example.com/` vs a config of
/// `https://id.example.com` should still match — any stricter check
/// would force operators to memorise the provider's exact canonical
/// form.
fn issuer_matches(a: &str, b: &str) -> bool {
    a.trim_end_matches('/') == b.trim_end_matches('/')
}

fn validate_oidc_metadata_urls(config: &OidcConfig) -> Result<()> {
    validate_oidc_https_or_loopback(&config.issuer, "oidc discovered issuer")?;
    validate_oidc_https_or_loopback(
        &config.authorization_endpoint,
        "oidc authorization_endpoint",
    )?;
    validate_oidc_https_or_loopback(&config.jwks_uri, "oidc jwks_uri")?;
    if let Some(endpoint) = config.token_endpoint.as_deref() {
        validate_oidc_https_or_loopback(endpoint, "oidc token_endpoint")?;
    }
    if let Some(endpoint) = config.userinfo_endpoint.as_deref() {
        validate_oidc_https_or_loopback(endpoint, "oidc userinfo_endpoint")?;
    }
    Ok(())
}

fn validate_oidc_https_or_loopback(url: &str, label: &str) -> Result<()> {
    let parsed = reqwest::Url::parse(url)
        .map_err(|e| DysonError::Config(format!("{label} is not a valid URL: {e}")))?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(DysonError::Config(format!(
            "{label} must not include userinfo"
        )));
    }
    match parsed.scheme() {
        "https" => Ok(()),
        "http" if parsed.host_str().is_some_and(is_loopback_host) => Ok(()),
        "http" => Err(DysonError::Config(format!(
            "{label} must use https unless it points at loopback"
        ))),
        scheme => Err(DysonError::Config(format!(
            "{label} must use https, got scheme {scheme:?}"
        ))),
    }
}

fn is_loopback_host(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    host.trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<IpAddr>()
        .is_ok_and(|ip| ip.is_loopback())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn issuer_matches_normalises_trailing_slash() {
        assert!(issuer_matches("https://idp", "https://idp/"));
        assert!(issuer_matches("https://idp/", "https://idp"));
        assert!(!issuer_matches("https://idp", "https://other"));
    }

    #[tokio::test]
    async fn missing_header_is_unauthorized() {
        // Build directly (no discover) so the test stays offline.
        let auth = OidcAuth {
            config: OidcConfig {
                issuer: "https://idp".into(),
                authorization_endpoint: "https://idp/authorize".into(),
                jwks_uri: "https://idp/jwks".into(),
                token_endpoint: None,
                userinfo_endpoint: None,
            },
            audience: "dyson".into(),
            expected_issuer: "https://idp".into(),
            required_scopes: vec![],
            allowed_sub: None,
            algorithms: vec![Algorithm::RS256],
            jwks: Arc::new(RwLock::new(None)),
            last_refresh_attempt: std::sync::Mutex::new(None),
            fetch_gate: tokio::sync::Mutex::new(()),
            http: crate::http::client().clone(),
        };
        let headers = hyper::HeaderMap::new();
        assert!(auth.validate_request(&headers).await.is_err());
    }

    // -----------------------------------------------------------------
    // Coverage for the verification path.  We use HS256 with a known
    // shared secret because RSA key generation in tests would either
    // pull in a heavy generator dep or hardcode a key, neither
    // worthwhile when the verifier is algorithm-agnostic past the
    // alg-allowlist check.  The discover path is exercised separately
    // via wiremock.
    // -----------------------------------------------------------------

    use base64::Engine;
    use jsonwebtoken::{EncodingKey, Header};
    use std::collections::HashMap;
    use std::time::{SystemTime, UNIX_EPOCH};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn now_secs() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }

    /// Build an `OidcAuth` whose JWKS is preloaded with one HMAC key.
    /// Lets verification tests run entirely offline.
    fn hs256_auth(
        kid: &str,
        secret: &[u8],
        audience: &str,
        issuer: &str,
        required_scopes: Vec<String>,
        algorithms: Vec<Algorithm>,
    ) -> OidcAuth {
        let k_b64 = base64::engine::general_purpose::STANDARD.encode(secret);
        let jwks = JwkSet {
            keys: vec![Jwk {
                kid: kid.to_string(),
                alg: Some("HS256".to_string()),
                kty: Some("oct".to_string()),
                n: None,
                e: None,
                x: None,
                y: None,
                k: Some(k_b64),
            }],
        };
        OidcAuth {
            config: OidcConfig {
                issuer: issuer.to_string(),
                authorization_endpoint: format!("{issuer}/authorize"),
                jwks_uri: format!("{issuer}/jwks"),
                token_endpoint: Some(format!("{issuer}/token")),
                userinfo_endpoint: None,
            },
            audience: audience.to_string(),
            expected_issuer: issuer.to_string(),
            required_scopes,
            allowed_sub: None,
            algorithms,
            jwks: Arc::new(RwLock::new(Some(JwksCache {
                jwks,
                fetched_at: Instant::now(),
            }))),
            last_refresh_attempt: std::sync::Mutex::new(None),
            fetch_gate: tokio::sync::Mutex::new(()),
            http: crate::http::client().clone(),
        }
    }

    fn mint_hs256_token(kid: &str, secret: &[u8], claims: serde_json::Value) -> String {
        let mut header = Header::new(Algorithm::HS256);
        header.kid = Some(kid.to_string());
        jsonwebtoken::encode(&header, &claims, &EncodingKey::from_secret(secret)).unwrap()
    }

    fn header_with(token: &str) -> hyper::HeaderMap {
        let mut h = hyper::HeaderMap::new();
        h.insert("authorization", format!("Bearer {token}").parse().unwrap());
        h
    }

    #[tokio::test]
    async fn validates_hs256_token_when_algorithm_is_allowed() {
        let secret = b"shared-secret-for-tests";
        let auth = hs256_auth(
            "kid-1",
            secret,
            "dyson-web",
            "https://idp",
            vec![],
            vec![Algorithm::HS256],
        );
        let claims = serde_json::json!({
            "iss": "https://idp",
            "aud": "dyson-web",
            "sub": "alice",
            "exp": now_secs() + 60,
            "nbf": now_secs() - 60,
        });
        let token = mint_hs256_token("kid-1", secret, claims);
        let info = auth.validate_request(&header_with(&token)).await.unwrap();
        assert_eq!(info.identity, "oidc");
        assert_eq!(info.metadata.get("sub").map(String::as_str), Some("alice"));
    }

    #[tokio::test]
    async fn rejects_hs256_when_only_rs256_allowed() {
        // The algorithm-allowlist check must reject HS256 even when a
        // matching JWK is in the cache — without this, a public RSA
        // key in JWKS plus an attacker-minted HS256 token would
        // verify with the public key as the shared secret.
        let secret = b"trap";
        let auth = hs256_auth(
            "kid-1",
            secret,
            "dyson-web",
            "https://idp",
            vec![],
            vec![Algorithm::RS256],
        );
        let token = mint_hs256_token(
            "kid-1",
            secret,
            serde_json::json!({
                "iss": "https://idp",
                "aud": "dyson-web",
                "sub": "alice",
                "exp": now_secs() + 60,
            }),
        );
        assert!(auth.validate_request(&header_with(&token)).await.is_err());
    }

    #[tokio::test]
    async fn rejects_alg_none() {
        // Build a valid `alg: none` token by hand.  jsonwebtoken's
        // public encoder refuses to mint one (good!), so we craft the
        // bytes directly: header + payload + empty signature.
        let header = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
            serde_json::to_string(&serde_json::json!({
                "alg": "none",
                "kid": "kid-1",
                "typ": "JWT",
            }))
            .unwrap(),
        );
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
            serde_json::to_string(&serde_json::json!({
                "iss": "https://idp",
                "aud": "dyson-web",
                "sub": "alice",
                "exp": now_secs() + 60,
            }))
            .unwrap(),
        );
        let token = format!("{header}.{payload}.");

        let auth = hs256_auth(
            "kid-1",
            b"any",
            "dyson-web",
            "https://idp",
            vec![],
            vec![Algorithm::HS256],
        );
        // jsonwebtoken's `decode_header` may itself refuse `alg: none`.
        // Either path lands on Err — the *result* is what we care about.
        assert!(auth.validate_request(&header_with(&token)).await.is_err());
    }

    #[tokio::test]
    async fn rejects_expired_token() {
        let secret = b"s";
        let auth = hs256_auth(
            "k",
            secret,
            "aud",
            "https://idp",
            vec![],
            vec![Algorithm::HS256],
        );
        // jsonwebtoken's default leeway is 60s, so we expire well past
        // that threshold to land outside any tolerance window.
        let token = mint_hs256_token(
            "k",
            secret,
            serde_json::json!({
                "iss": "https://idp",
                "aud": "aud",
                "sub": "x",
                "exp": now_secs() - 600, // expired 10 minutes ago
            }),
        );
        assert!(auth.validate_request(&header_with(&token)).await.is_err());
    }

    #[tokio::test]
    async fn rejects_token_not_yet_valid() {
        let secret = b"s";
        let auth = hs256_auth(
            "k",
            secret,
            "aud",
            "https://idp",
            vec![],
            vec![Algorithm::HS256],
        );
        // jsonwebtoken's default leeway is 60s; pick an nbf comfortably
        // outside that window.
        let token = mint_hs256_token(
            "k",
            secret,
            serde_json::json!({
                "iss": "https://idp",
                "aud": "aud",
                "sub": "x",
                "exp": now_secs() + 1200,
                "nbf": now_secs() + 600, // valid 10 minutes from now
            }),
        );
        assert!(auth.validate_request(&header_with(&token)).await.is_err());
    }

    #[tokio::test]
    async fn rejects_wrong_audience() {
        let secret = b"s";
        let auth = hs256_auth(
            "k",
            secret,
            "dyson-web",
            "https://idp",
            vec![],
            vec![Algorithm::HS256],
        );
        let token = mint_hs256_token(
            "k",
            secret,
            serde_json::json!({
                "iss": "https://idp",
                "aud": "other-app",
                "sub": "x",
                "exp": now_secs() + 60,
            }),
        );
        assert!(auth.validate_request(&header_with(&token)).await.is_err());
    }

    #[tokio::test]
    async fn rejects_wrong_issuer() {
        let secret = b"s";
        let auth = hs256_auth(
            "k",
            secret,
            "aud",
            "https://idp",
            vec![],
            vec![Algorithm::HS256],
        );
        let token = mint_hs256_token(
            "k",
            secret,
            serde_json::json!({
                "iss": "https://attacker",
                "aud": "aud",
                "sub": "x",
                "exp": now_secs() + 60,
            }),
        );
        assert!(auth.validate_request(&header_with(&token)).await.is_err());
    }

    #[tokio::test]
    async fn allowed_sub_locks_instance_to_a_single_user() {
        // When `allowed_sub` is set, only tokens whose `sub` matches
        // are accepted — the rest of the auth surface (signature,
        // exp, aud, iss, scopes) remains unchanged.  This is the
        // single-operator deployment shape: an OIDC client_id might
        // be shared across an enterprise, but only one identity
        // should be able to drive this dyson instance.
        let secret = b"sub-secret";
        let mut auth = hs256_auth(
            "k",
            secret,
            "aud",
            "https://idp",
            vec![],
            vec![Algorithm::HS256],
        );
        auth.allowed_sub = Some("alice@example.com".to_string());

        // Matching sub passes.
        let alice = mint_hs256_token(
            "k",
            secret,
            serde_json::json!({
                "iss": "https://idp",
                "aud": "aud",
                "sub": "alice@example.com",
                "exp": now_secs() + 60,
            }),
        );
        let info = auth.validate_request(&header_with(&alice)).await.unwrap();
        assert_eq!(
            info.metadata.get("sub").map(String::as_str),
            Some("alice@example.com")
        );

        // Different sub — even with valid signature / iss / aud — rejected.
        let bob = mint_hs256_token(
            "k",
            secret,
            serde_json::json!({
                "iss": "https://idp",
                "aud": "aud",
                "sub": "bob@example.com",
                "exp": now_secs() + 60,
            }),
        );
        assert!(auth.validate_request(&header_with(&bob)).await.is_err());
    }

    #[tokio::test]
    async fn unset_allowed_sub_accepts_any_sub() {
        // Default behaviour — when allowed_sub is None every valid
        // token authenticates regardless of `sub`.  Backwards-compatible
        // with deployments that already trust the audience check alone.
        let secret = b"any-secret";
        let auth = hs256_auth(
            "k",
            secret,
            "aud",
            "https://idp",
            vec![],
            vec![Algorithm::HS256],
        );
        // hs256_auth leaves allowed_sub unset (None) — assert that.
        assert!(auth.allowed_sub.is_none());
        for sub in ["alice", "bob", "carol"] {
            let token = mint_hs256_token(
                "k",
                secret,
                serde_json::json!({
                    "iss": "https://idp",
                    "aud": "aud",
                    "sub": sub,
                    "exp": now_secs() + 60,
                }),
            );
            assert!(
                auth.validate_request(&header_with(&token)).await.is_ok(),
                "sub={sub} must pass when unset"
            );
        }
    }

    #[tokio::test]
    async fn required_scopes_must_all_appear_order_does_not_matter() {
        let secret = b"s";
        let auth = hs256_auth(
            "k",
            secret,
            "aud",
            "https://idp",
            vec!["dyson:api".to_string(), "openid".to_string()],
            vec![Algorithm::HS256],
        );
        // Reverse order from required: still passes.
        let ok = mint_hs256_token(
            "k",
            secret,
            serde_json::json!({
                "iss": "https://idp",
                "aud": "aud",
                "sub": "x",
                "exp": now_secs() + 60,
                "scope": "openid email dyson:api profile",
            }),
        );
        assert!(auth.validate_request(&header_with(&ok)).await.is_ok());

        // Missing one of the required scopes.
        let bad = mint_hs256_token(
            "k",
            secret,
            serde_json::json!({
                "iss": "https://idp",
                "aud": "aud",
                "sub": "x",
                "exp": now_secs() + 60,
                "scope": "openid email",
            }),
        );
        assert!(auth.validate_request(&header_with(&bad)).await.is_err());

        // Empty scope claim with required_scopes set: rejected.
        let no_scope = mint_hs256_token(
            "k",
            secret,
            serde_json::json!({
                "iss": "https://idp",
                "aud": "aud",
                "sub": "x",
                "exp": now_secs() + 60,
            }),
        );
        assert!(
            auth.validate_request(&header_with(&no_scope))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn jwks_refresh_on_kid_miss_picks_up_rotated_key() {
        // Start with a JWKS that contains kid "old".  Rotate the IdP to
        // kid "new" and verify the auth refetches and accepts a "new"-
        // signed token.  Drives the cold-cache → first-fetch (kid miss
        // refresh) path of `validate_request`.
        let server = MockServer::start().await;

        // First request to /jwks returns the rotated set (no "old").
        let new_secret = b"rotated-secret";
        let new_k = base64::engine::general_purpose::STANDARD.encode(new_secret);
        let rotated = serde_json::json!({
            "keys": [{
                "kid": "new",
                "kty": "oct",
                "alg": "HS256",
                "k": new_k,
            }]
        });
        Mock::given(method("GET"))
            .and(path("/jwks"))
            .respond_with(ResponseTemplate::new(200).set_body_json(&rotated))
            .mount(&server)
            .await;

        // Pre-populate the cache with an obsolete "old" key so the
        // first decode_key_for(kid="new") call misses → forces a
        // refresh against the wiremock server.
        let old_secret = b"old-secret";
        let old_k = base64::engine::general_purpose::STANDARD.encode(old_secret);
        let cached = JwkSet {
            keys: vec![Jwk {
                kid: "old".into(),
                alg: Some("HS256".into()),
                kty: Some("oct".into()),
                n: None,
                e: None,
                x: None,
                y: None,
                k: Some(old_k),
            }],
        };
        let auth = OidcAuth {
            config: OidcConfig {
                issuer: "https://idp".into(),
                authorization_endpoint: "https://idp/authorize".into(),
                jwks_uri: format!("{}/jwks", server.uri()),
                token_endpoint: None,
                userinfo_endpoint: None,
            },
            audience: "dyson-web".into(),
            expected_issuer: "https://idp".into(),
            required_scopes: vec![],
            allowed_sub: None,
            algorithms: vec![Algorithm::HS256],
            jwks: Arc::new(RwLock::new(Some(JwksCache {
                jwks: cached,
                // Fetched far in the past so MIN_JWKS_REFRESH doesn't
                // gate the kid-miss-driven refresh.
                fetched_at: Instant::now() - std::time::Duration::from_secs(3600),
            }))),
            last_refresh_attempt: std::sync::Mutex::new(None),
            fetch_gate: tokio::sync::Mutex::new(()),
            http: crate::http::client().clone(),
        };

        let token = mint_hs256_token(
            "new",
            new_secret,
            serde_json::json!({
                "iss": "https://idp",
                "aud": "dyson-web",
                "sub": "alice",
                "exp": now_secs() + 60,
            }),
        );
        let info = auth.validate_request(&header_with(&token)).await.unwrap();
        assert_eq!(info.identity, "oidc");
    }

    fn hs256_jwks(kid: &str, secret: &[u8]) -> serde_json::Value {
        let k = base64::engine::general_purpose::STANDARD.encode(secret);
        serde_json::json!({"keys": [{"kid": kid, "kty": "oct", "alg": "HS256", "k": k}]})
    }

    #[tokio::test]
    async fn a_withdrawn_key_stops_verifying_once_the_set_expires() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/jwks"))
            .respond_with(ResponseTemplate::new(200).set_body_json(hs256_jwks("k2", b"new")))
            .mount(&server)
            .await;
        let mut auth = hs256_auth(
            "k1",
            b"leaked",
            "aud",
            "https://idp",
            vec![],
            vec![Algorithm::HS256],
        );
        auth.config.jwks_uri = format!("{}/jwks", server.uri());
        let token = mint_hs256_token(
            "k1",
            b"leaked",
            serde_json::json!({
                "iss": "https://idp", "aud": "aud", "sub": "x", "exp": now_secs() + 60,
            }),
        );
        // Fresh set: no fetch.
        assert!(auth.validate_request(&header_with(&token)).await.is_ok());
        assert!(server.received_requests().await.unwrap().is_empty());

        auth.jwks.write().await.as_mut().unwrap().fetched_at =
            Instant::now() - MIN_JWKS_REFRESH - Duration::from_secs(1);
        assert!(auth.validate_request(&header_with(&token)).await.is_err());
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn an_unreachable_provider_keeps_the_old_keys_and_is_not_hammered() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/jwks"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&server)
            .await;
        let mut auth = hs256_auth(
            "k1",
            b"s",
            "aud",
            "https://idp",
            vec![],
            vec![Algorithm::HS256],
        );
        auth.config.jwks_uri = format!("{}/jwks", server.uri());
        auth.jwks.write().await.as_mut().unwrap().fetched_at =
            Instant::now() - MIN_JWKS_REFRESH - Duration::from_secs(1);
        let token = mint_hs256_token(
            "k1",
            b"s",
            serde_json::json!({
                "iss": "https://idp", "aud": "aud", "sub": "x", "exp": now_secs() + 60,
            }),
        );
        for _ in 0..5 {
            assert!(auth.validate_request(&header_with(&token)).await.is_ok());
        }
        assert_eq!(server.received_requests().await.unwrap().len(), 1);

        // Not for ever: past the stale limit the old keys are refused.
        if let Some(long_ago) = Instant::now().checked_sub(MAX_STALE_JWKS) {
            auth.jwks.write().await.as_mut().unwrap().fetched_at = long_ago;
            assert!(auth.validate_request(&header_with(&token)).await.is_err());
        }
    }

    #[tokio::test]
    async fn unknown_kid_flood_causes_at_most_one_jwks_fetch() {
        // Every token below has a valid alg but a kid the IdP never
        // issued.  Before the floor each one forced its own JWKS fetch.
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/jwks"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"keys": []})))
            .mount(&server)
            .await;

        let mut auth = hs256_auth(
            "real",
            b"s",
            "aud",
            "https://idp",
            vec![],
            vec![Algorithm::HS256],
        );
        auth.config.jwks_uri = format!("{}/jwks", server.uri());
        // Old enough that the first kid miss is allowed to refresh.
        auth.jwks.write().await.as_mut().unwrap().fetched_at =
            Instant::now() - std::time::Duration::from_secs(3600);

        for i in 0..10 {
            let token = mint_hs256_token(
                &format!("forged-{i}"),
                b"attacker",
                serde_json::json!({
                    "iss": "https://idp",
                    "aud": "aud",
                    "sub": "x",
                    "exp": now_secs() + 60,
                }),
            );
            assert!(auth.validate_request(&header_with(&token)).await.is_err());
        }
        let fetches = server.received_requests().await.unwrap().len();
        assert_eq!(fetches, 1, "forged kids caused {fetches} JWKS fetches");
    }

    #[tokio::test]
    async fn failing_jwks_endpoint_is_throttled_too() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/jwks"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&server)
            .await;

        let mut auth = hs256_auth(
            "real",
            b"s",
            "aud",
            "https://idp",
            vec![],
            vec![Algorithm::HS256],
        );
        auth.config.jwks_uri = format!("{}/jwks", server.uri());
        auth.jwks.write().await.as_mut().unwrap().fetched_at =
            Instant::now() - std::time::Duration::from_secs(3600);

        for i in 0..5 {
            let token = mint_hs256_token(
                &format!("forged-{i}"),
                b"attacker",
                serde_json::json!({"iss": "https://idp", "aud": "aud", "sub": "x", "exp": now_secs() + 60}),
            );
            assert!(auth.validate_request(&header_with(&token)).await.is_err());
        }
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn discover_succeeds_against_http_issuer() {
        // wiremock binds on loopback http; round-trip through .well-known
        // and assert local-dev issuers still work.
        let server = MockServer::start().await;
        let issuer = server.uri();

        let body = serde_json::json!({
            "issuer": issuer,
            "authorization_endpoint": format!("{issuer}/authorize"),
            "jwks_uri": format!("{issuer}/jwks"),
            "token_endpoint": format!("{issuer}/token"),
        });
        Mock::given(method("GET"))
            .and(path("/.well-known/openid-configuration"))
            .respond_with(ResponseTemplate::new(200).set_body_json(&body))
            .mount(&server)
            .await;

        let auth = OidcAuth::discover(&issuer, "dyson-web".to_string(), vec![], None, None)
            .await
            .expect("discover should succeed");
        assert_eq!(auth.issuer(), issuer);
        assert_eq!(
            auth.token_endpoint(),
            Some(format!("{issuer}/token").as_str())
        );
    }

    #[tokio::test]
    async fn discover_rejects_plain_http_non_loopback_issuer() {
        let err = match OidcAuth::discover(
            "http://idp.example.com",
            "dyson-web".to_string(),
            vec![],
            None,
            None,
        )
        .await
        {
            Ok(_) => panic!("non-loopback HTTP issuers must be rejected before discovery"),
            Err(err) => err,
        };
        let msg = format!("{err}");
        assert!(msg.contains("must use https"), "got: {msg}");
    }

    #[tokio::test]
    async fn discover_rejects_plain_http_jwks_uri() {
        let server = MockServer::start().await;
        let issuer = server.uri();

        let body = serde_json::json!({
            "issuer": issuer,
            "authorization_endpoint": format!("{issuer}/authorize"),
            "jwks_uri": "http://idp.example.com/jwks",
        });
        Mock::given(method("GET"))
            .and(path("/.well-known/openid-configuration"))
            .respond_with(ResponseTemplate::new(200).set_body_json(&body))
            .mount(&server)
            .await;

        let err =
            match OidcAuth::discover(&issuer, "dyson-web".to_string(), vec![], None, None).await {
                Ok(_) => panic!("metadata must not downgrade JWKS to plaintext HTTP"),
                Err(err) => err,
            };
        let msg = format!("{err}");
        assert!(msg.contains("oidc jwks_uri"), "got: {msg}");
        assert!(msg.contains("must use https"), "got: {msg}");
    }

    #[tokio::test]
    async fn discover_normalises_trailing_slash_on_issuer() {
        // Operator puts a trailing slash on the issuer in dyson.json
        // but the IdP advertises the same URL without the slash.  Must
        // accept rather than fail with a mysterious mismatch error.
        let server = MockServer::start().await;
        let issuer = server.uri();
        let body = serde_json::json!({
            "issuer": issuer, // no trailing slash
            "authorization_endpoint": format!("{issuer}/authorize"),
            "jwks_uri": format!("{issuer}/jwks"),
        });
        Mock::given(method("GET"))
            .and(path("/.well-known/openid-configuration"))
            .respond_with(ResponseTemplate::new(200).set_body_json(&body))
            .mount(&server)
            .await;

        let with_trailing = format!("{issuer}/");
        let auth = OidcAuth::discover(&with_trailing, "aud".into(), vec![], None, None).await;
        assert!(auth.is_ok(), "trailing-slash mismatch must be tolerated");
    }

    #[tokio::test]
    async fn discover_rejects_when_advertised_issuer_does_not_match() {
        let server = MockServer::start().await;
        let body = serde_json::json!({
            "issuer": "https://different-issuer.example.com",
            "authorization_endpoint": "https://idp/authorize",
            "jwks_uri": "https://idp/jwks",
        });
        Mock::given(method("GET"))
            .and(path("/.well-known/openid-configuration"))
            .respond_with(ResponseTemplate::new(200).set_body_json(&body))
            .mount(&server)
            .await;
        let auth = OidcAuth::discover(&server.uri(), "aud".into(), vec![], None, None).await;
        assert!(auth.is_err(), "issuer mismatch must fail discovery");
    }

    #[tokio::test]
    async fn discover_propagates_http_failure() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/.well-known/openid-configuration"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        let auth = OidcAuth::discover(&server.uri(), "aud".into(), vec![], None, None).await;
        assert!(auth.is_err(), "5xx during discovery must fail fast");
    }

    #[test]
    fn auth_info_metadata_records_sub() {
        // Sanity-check the AuthInfo carrier so the metadata field used
        // by callers (e.g. structured access logs) keeps working.
        let mut info = AuthInfo::new("oidc");
        info.metadata.insert("sub".into(), "alice".into());
        let map: &HashMap<String, String> = &info.metadata;
        assert_eq!(map.get("sub").map(String::as_str), Some("alice"));
    }
}

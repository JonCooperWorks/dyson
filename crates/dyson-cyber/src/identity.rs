//! Loopback workload-identity forwarder for Dyson Cyber launchers.
//!
//! Dyson itself attaches `x-dyson-workload-identity` natively on its own
//! outbound Swarm requests, but Strix and Mantis Python clients speak stock
//! OpenAI / Streamable-HTTP MCP and cannot add or rotate the kubelet token.
//! In cyber mode Dyson runs `dyson-identity-forwarder` on `127.0.0.1:6081`
//! with `.allowing_mcp()`, forwarding `/llm/*` and `/mcp/*` to Swarm's real
//! upstream URL (updated live by `/api/admin/configure`) with the pod's
//! projected identity token.

use std::path::PathBuf;
use std::sync::{Arc, RwLock};

#[cfg(test)]
pub use dyson_identity_forwarder::router;
pub use dyson_identity_forwarder::{Forwarder, HEADER, TOKEN_FILE, read_token, serve};

/// Dynamically-updated real Swarm LLM proxy URL (`https://<swarm>/llm`),
/// read by the loopback forwarder on every request.
#[derive(Clone, Default)]
pub struct UpstreamState {
    inner: Arc<RwLock<Option<String>>>,
}

impl UpstreamState {
    pub fn new(initial: Option<String>) -> Self {
        Self {
            inner: Arc::new(RwLock::new(initial)),
        }
    }

    pub fn set(&self, upstream: Option<String>) {
        *self.inner.write().unwrap_or_else(|e| e.into_inner()) =
            upstream.filter(|u| !u.trim().is_empty());
    }

    pub fn get(&self) -> Option<String> {
        self.inner.read().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

/// Build the cyber-mode loopback forwarder allowing both `/llm/*` and
/// `/mcp/*` paths to Swarm's upstream URL.
pub fn forwarder(upstream: UpstreamState, token: PathBuf) -> Forwarder {
    Forwarder::new(
        Box::new(move || upstream.get().ok_or("no Swarm upstream")),
        token,
    )
    .allowing_mcp()
}

/// Build the cyber-mode loopback forwarder using the pod's projected
/// Kubernetes identity token at [`TOKEN_FILE`].
pub fn guest(upstream: UpstreamState) -> Forwarder {
    forwarder(upstream, PathBuf::from(TOKEN_FILE))
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use axum::http::{HeaderMap, StatusCode, Uri};
    use serde_json::{Value, json};

    use super::*;

    type Seen = Arc<Mutex<Vec<(String, Option<String>, Option<String>, String)>>>;

    async fn swarm() -> (u16, Seen) {
        let seen: Seen = Arc::default();
        let record = seen.clone();
        let app =
            axum::Router::new().fallback(move |uri: Uri, headers: HeaderMap, body: String| {
                let record = record.clone();
                async move {
                    let header = |name: &str| {
                        headers
                            .get(name)
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_owned)
                    };
                    record.lock().unwrap().push((
                        uri.to_string(),
                        header("authorization"),
                        header(HEADER),
                        body,
                    ));
                    (StatusCode::CREATED, axum::Json(json!({"ok": true})))
                }
            });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (port, seen)
    }

    struct Lab {
        base: String,
        seen: Seen,
        token: PathBuf,
        upstream: UpstreamState,
        _temp: tempfile::TempDir,
    }

    async fn lab(allow_loopback: bool) -> Lab {
        let temp = tempfile::tempdir().unwrap();
        let (port, seen) = swarm().await;
        let upstream = UpstreamState::new(Some(format!("http://127.0.0.1:{port}/llm")));
        let token = temp.path().join("token");
        std::fs::write(&token, "eyJ.pod.sig\n").unwrap();
        let mut fwd = forwarder(upstream.clone(), token.clone());
        if allow_loopback {
            fwd = fwd.allowing_loopback();
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, router(Arc::new(fwd))).await.unwrap();
        });
        Lab {
            base: format!("http://{addr}"),
            seen,
            token,
            upstream,
            _temp: temp,
        }
    }

    #[tokio::test]
    async fn requests_for_llm_and_mcp_reach_swarm_with_pods_identity() {
        let lab = lab(true).await;
        let client = reqwest::Client::new();

        let llm_resp = client
            .post(format!(
                "{}/llm/openrouter/v1/chat/completions?x=1",
                lab.base
            ))
            .bearer_auth("pt_x")
            .header(HEADER, "forged")
            .json(&json!({"model": "swarm-cyber"}))
            .send()
            .await
            .unwrap();
        assert_eq!(llm_resp.status(), 201);
        assert_eq!(llm_resp.json::<Value>().await.unwrap(), json!({"ok": true}));

        let mcp_resp = client
            .post(format!("{}/mcp/inst-1/github", lab.base))
            .bearer_auth("mcp_tok")
            .header(HEADER, "forged-mcp")
            .json(&json!({"jsonrpc": "2.0", "method": "tools/list"}))
            .send()
            .await
            .unwrap();
        assert_eq!(mcp_resp.status(), 201);

        std::fs::remove_file(&lab.token).unwrap();
        let no_token_resp = client
            .get(format!("{}/llm/openrouter/v1/models", lab.base))
            .bearer_auth("pt_x")
            .header(HEADER, "forged")
            .send()
            .await
            .unwrap();
        assert_eq!(no_token_resp.status(), 201);

        let seen = lab.seen.lock().unwrap().clone();
        assert_eq!(
            seen,
            [
                (
                    "/llm/openrouter/v1/chat/completions?x=1".to_owned(),
                    Some("Bearer pt_x".to_owned()),
                    Some("eyJ.pod.sig".to_owned()),
                    r#"{"model":"swarm-cyber"}"#.to_owned(),
                ),
                (
                    "/mcp/inst-1/github".to_owned(),
                    Some("Bearer mcp_tok".to_owned()),
                    Some("eyJ.pod.sig".to_owned()),
                    r#"{"jsonrpc":"2.0","method":"tools/list"}"#.to_owned(),
                ),
                (
                    "/llm/openrouter/v1/models".to_owned(),
                    Some("Bearer pt_x".to_owned()),
                    None,
                    String::new(),
                ),
            ]
        );
    }

    #[tokio::test]
    async fn non_proxy_paths_and_loopback_upstream_are_refused() {
        let local = lab(true).await;
        let client = reqwest::Client::new();
        for path in [
            "/v1/admin",
            "/llmx/v1/models",
            "/mcpx/inst/server",
            "/",
            "/llm/../v1/admin",
            "/mcp/../v1/admin",
        ] {
            let response = client
                .get(format!("{}{path}", local.base))
                .bearer_auth("pt_x")
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 404, "{path}");
        }
        assert!(local.seen.lock().unwrap().is_empty());

        let production = lab(false).await;
        let response = client
            .get(format!("{}/llm/openrouter/v1/models", production.base))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 502);
        assert!(production.seen.lock().unwrap().is_empty());

        // Clearing upstream returns 502.
        local.upstream.set(None);
        let response = client
            .get(format!("{}/llm/openrouter/v1/models", local.base))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 502);
    }

    #[tokio::test]
    async fn the_forwarder_listens_on_loopback_only() {
        let fwd = Arc::new(forwarder(UpstreamState::default(), "/none".into()));
        let error = serve("0.0.0.0:0".parse().unwrap(), fwd).await.unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    }
}

// ===========================================================================
// `dyson swarm` — boot mode for running inside a Kata-isolated
// Kubernetes pod under the dyson-orchestrator (swarm).
//
// Reads the env envelope swarm injects on sandbox creation:
//   - SWARM_BEARER_TOKEN — auth secret the dyson_proxy stamps on every
//     forwarded request
//   - SWARM_PROXY_URL    — base URL of swarm's /llm provider proxy
//   - SWARM_MODEL        — model id the agent talks to (e.g.
//                            "anthropic/claude-sonnet-4-5",
//                            "openai/gpt-4o"). No default — empty in
//                            warmup mode, required at instance boot.
//   - SWARM_TASK         — free-text task description (baked into
//                            workspace/IDENTITY.md)
//   - SWARM_NAME         — human-readable label
//   - SWARM_INSTANCE_ID  — swarm-side instance id
//
// Runtime tokens (proxy, ingest, state sync) never ship in the env; Swarm
// pushes them through /api/admin/configure after boot.
//
// Provider shape: swarm's /llm proxy fronts upstream LLM APIs. We
// configure the dyson agent as an `openai`-compatible client pointed at
// `<SWARM_PROXY_URL>/openrouter` — OpenRouter speaks the OpenAI Chat
// Completions protocol, so the same client transport works for any of
// its 200+ models. Switching to a different provider later is a one-
// path-segment change in this file.
//
// Synthesises a minimal dyson.json + a workspace skeleton, then hands off
// to the standard `listen` runtime so the HTTP controller serves the
// dyson_proxy on the standard port. There is no native sandbox inside
// the pod's Kata VM (the VM is the sandbox); we pass `dangerous_no_sandbox`
// so the agent loop accepts that posture.
// ===========================================================================

use std::path::{Path, PathBuf};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use dyson_common::state_sync::{ENV_INSTANCE_ID, ENV_PROXY_URL};
use serde_json::json;

use dyson::auth::HashedBearerAuth;
use dyson_core::error::{DysonError, Result};

fn swarm_http_auth(home: &Path, bearer: &str) -> Result<serde_json::Value> {
    if !bearer.is_empty() {
        return Ok(json!({"type":"swarm", "hash":HashedBearerAuth::hash(bearer)?}));
    }
    // A normal restart must not replace the configured instance's auth with
    // fleet bootstrap auth. A pinned instance with missing/corrupt auth fails.
    if home.join("configure_secret_hash").exists() {
        let doc: serde_json::Value =
            serde_json::from_slice(&std::fs::read(home.join("dyson.json")).map_err(|_| {
                DysonError::Config("configured instance HTTP auth is missing".into())
            })?)
            .map_err(|_| DysonError::Config("configured instance HTTP auth is invalid".into()))?;
        let hash = doc
            .get("controllers")
            .and_then(serde_json::Value::as_array)
            .and_then(|controllers| controllers.iter().find(|c| c["type"] == "http"))
            .and_then(|c| c["auth"]["hash"].as_str())
            .ok_or_else(|| {
                DysonError::Config("configured instance HTTP auth hash is missing".into())
            })?;
        HashedBearerAuth::from_phc(hash.to_owned())?;
        return Ok(json!({"type":"swarm", "hash":hash}));
    }
    let hash = std::fs::read_to_string("/etc/dyson/bootstrap-auth.hash")
        .map_err(|_| DysonError::Config("Swarm bootstrap auth hash is missing".into()))?;
    let hash = hash.trim();
    HashedBearerAuth::from_phc(hash.to_owned())?;
    Ok(json!({"type":"swarm", "hash":hash}))
}

const DEFAULT_BIND: &str = "0.0.0.0:80";
const DEFAULT_DYSON_HOME: &str = "/var/lib/dyson";

/// Provider name in `providers` that the `image_generate` tool reads
/// from.  Separate from the chat provider so the chat path keeps its
/// (working) `type: openai` shape and the image factory dispatches on
/// `LlmProvider::OpenRouter` for the modalities-aware code path.
const IMAGE_PROVIDER_NAME: &str = "openrouter-image";

/// Default image generation model on OpenRouter.  Picked because
/// Google's Gemini 3 image preview is the highest-quality general
/// image model available through the OpenRouter proxy today.
const DEFAULT_IMAGE_MODEL: &str = "google/gemini-3-pro-image-preview";

/// Native CLI providers backed by user subscriptions. OAuth and refresh stay
/// in Swarm; the CLIs receive only the instance-bound proxy token.
const CHATGPT_SUBSCRIPTION_PROVIDER: &str = "chatgpt-subscription";
const CLAUDE_SUBSCRIPTION_PROVIDER: &str = "claude-subscription";

struct SwarmBootEnv {
    bearer: String,
    bind: String,
    home: String,
    proxy_url: String,
    task: String,
    name: String,
    instance_id: String,
    model: String,
    cyber: bool,
    // Optional builtin-tool allowlist.  Swarm only stamps this on the
    // env envelope when the operator picked a strict subset (or asked
    // for zero tools); when unset, dyson registers every builtin.
    // Empty CSV ("") means "register zero tools".
    tools_csv: Option<String>,
}

impl SwarmBootEnv {
    fn from_env() -> Self {
        Self {
            bearer: std::env::var("SWARM_BEARER_TOKEN").unwrap_or_default(),
            bind: std::env::var("DYSON_BIND").unwrap_or_else(|_| DEFAULT_BIND.into()),
            home: std::env::var("DYSON_HOME").unwrap_or_else(|_| DEFAULT_DYSON_HOME.into()),
            proxy_url: std::env::var(ENV_PROXY_URL).unwrap_or_default(),
            task: std::env::var("SWARM_TASK").unwrap_or_default(),
            name: std::env::var("SWARM_NAME").unwrap_or_default(),
            instance_id: std::env::var(ENV_INSTANCE_ID).unwrap_or_default(),
            model: std::env::var("SWARM_MODEL").unwrap_or_default(),
            cyber: dyson::cyber::is_cyber_env_enabled(),
            tools_csv: std::env::var("SWARM_TOOLS").ok(),
        }
    }
}

fn prepare_swarm_dirs(home: &str, cyber: bool) -> Result<(PathBuf, PathBuf, PathBuf)> {
    let home_path = PathBuf::from(home);
    std::fs::create_dir_all(&home_path)
        .map_err(|e| DysonError::Config(format!("create dyson home {home}: {e}")))?;
    // In cyber mode, launchers expect the workspace at `/workspace` (overridable
    // for tests via `DYSON_WORKSPACE`) while Dyson's control files stay in
    // `DYSON_HOME` (`/var/lib/dyson`). Ordinary Dyson keeps `<home>/workspace`.
    let workspace = if cyber {
        std::env::var("DYSON_WORKSPACE")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/workspace"))
    } else {
        home_path.join("workspace")
    };
    std::fs::create_dir_all(&workspace)
        .map_err(|e| DysonError::Config(format!("create workspace {workspace:?}: {e}")))?;
    let chats = home_path.join("chats");
    std::fs::create_dir_all(&chats)
        .map_err(|e| DysonError::Config(format!("create chats dir {chats:?}: {e}")))?;
    Ok((home_path, workspace, chats))
}

fn seed_identity_md(workspace: &Path, env: &SwarmBootEnv) {
    // IDENTITY.md is what `Workspace::system_prompt` injects under the
    // "## IDENTITY" section of the agent's system prompt — so this is
    // the file the model actually reads on every turn.  Bake the task
    // in here too so the agent has its mission alongside its name.
    if !env.name.is_empty() || !env.instance_id.is_empty() || !env.task.is_empty() {
        let identity = workspace.join("IDENTITY.md");
        if !identity.exists() {
            let body = build_identity_md(&env.name, &env.instance_id, &env.task);
            let _ = std::fs::write(&identity, body);
        }
    }
}

fn write_swarm_dyson_json(
    home_path: &Path,
    workspace: &Path,
    chats: &Path,
    auth_block: serde_json::Value,
    env: &SwarmBootEnv,
) -> Result<PathBuf> {
    // Provider config — swarm's /llm proxy fronts the upstream LLM APIs.
    // The proxy token never ships in the env: Swarm delivers it through
    // /api/admin/configure. Until then the provider carries a placeholder
    // key, because Dyson's loader refuses base_url with an empty api_key
    // (defends against env-var fallback to a non-default endpoint).
    //
    // Dyson's loader also refuses to boot with no model set (validate_agent_model).
    // In warmup the agent never runs, so a placeholder model is fine; at
    // instance boot the operator must supply SWARM_MODEL via the create
    // request's env (swarm refuses the create otherwise — see the
    // orchestrator's instance.rs).
    let api_key = dyson::controller::WARMUP_PLACEHOLDER.to_string();
    let model_id = if env.model.is_empty() {
        dyson::controller::WARMUP_PLACEHOLDER.to_string()
    } else {
        env.model.clone()
    };
    let workspace_str = workspace.to_string_lossy().into_owned();
    let chats_str = chats.to_string_lossy().into_owned();
    let tools = env.tools_csv.as_deref().map(|csv| {
        csv.split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .collect::<Vec<_>>()
    });
    let cfg = build_swarm_config(SwarmConfigInputs {
        bind: &env.bind,
        proxy_url: &env.proxy_url,
        api_key: &api_key,
        model_id: &model_id,
        workspace_str: &workspace_str,
        chats_str: &chats_str,
        instance_id: &env.instance_id,
        auth_block,
        tools: tools.as_deref(),
        cyber: env.cyber,
    });

    let cfg_path = home_path.join("dyson.json");
    let cfg_bytes = serde_json::to_vec_pretty(&cfg)
        .map_err(|e| DysonError::Config(format!("serialize dyson.json: {e}")))?;
    std::fs::write(&cfg_path, cfg_bytes)
        .map_err(|e| DysonError::Config(format!("write {cfg_path:?}: {e}")))?;
    Ok(cfg_path)
}

fn init_cyber_boot_files(proxy_url: &str, instance_id: &str) {
    let forwarder_bind = dyson_cyber::launcher_env::DEFAULT_FORWARDER_BIND;
    dyson::cyber::spawn_identity_forwarder(
        forwarder_bind,
        (!proxy_url.is_empty()).then_some(proxy_url),
    );
    if let Err(e) = dyson_cyber::launcher_env::write_launcher_env(
        std::path::Path::new(dyson_cyber::launcher_env::DEFAULT_LAUNCHER_ENV),
        &dyson_cyber::launcher_env::LauncherEnvConfig {
            proxy_url: dyson_cyber::launcher_env::forwarder_llm_url(forwarder_bind),
            proxy_token: None,
            instance_id: (!instance_id.is_empty()).then(|| instance_id.to_owned()),
        },
    ) {
        tracing::warn!(error = %e, "cyber: failed to write initial launcher.env");
    }
    if let Err(e) = dyson_cyber::launcher_env::write_mcp_servers(
        std::path::Path::new(dyson_cyber::launcher_env::DEFAULT_MCP_CONFIG),
        &serde_json::Map::new(),
        dyson_cyber::launcher_env::normalize_swarm_llm_upstream(proxy_url).as_deref(),
        &dyson_cyber::launcher_env::forwarder_origin(forwarder_bind),
    ) {
        tracing::warn!(error = %e, "cyber: failed to write initial mcp-servers.json");
    }
}

fn consume_configure_preseed(home_path: &Path) {
    // If swarm placed a configure-secret preseed file in the dyson
    // home before bringing the instance up, hash it into
    // configure_secret_hash now — before the HTTP listener is bound —
    // so /api/admin/configure has no TOFU mint window.
    match dyson::controller::http::preseed_configure_hash(home_path) {
        Ok(true) => tracing::info!("preseed: configure secret hashed at boot"),
        Ok(false) => {}
        Err(e) => tracing::warn!(error = %e, "preseed: failed to consume configure preseed"),
    }
}

pub async fn run() -> Result<()> {
    let env = SwarmBootEnv::from_env();
    let (home_path, workspace, chats) = prepare_swarm_dirs(&env.home, env.cyber)?;
    seed_identity_md(&workspace, &env);

    // Materialize the box's SSH identity into ~/.ssh from the SWARM_SSH_*
    // envelope so the agent has a stable key to push to git / SSH out with.
    // Written to the process HOME (dyson runs as root → /root/.ssh), not
    // DYSON_HOME, since ssh/git read $HOME/.ssh. Idempotent: a rotation or
    // a user-placed key always wins. Best-effort — a bad key must not block
    // boot.
    if let Err(e) = seed_ssh_key_from_env() {
        tracing::warn!(error = %e, "swarm: failed to seed ~/.ssh from SWARM_SSH_*");
    }

    let auth_block = swarm_http_auth(&home_path, &env.bearer)?;
    let cfg_path = write_swarm_dyson_json(&home_path, &workspace, &chats, auth_block, &env)?;

    if env.cyber {
        init_cyber_boot_files(&env.proxy_url, &env.instance_id);
    }

    consume_configure_preseed(&home_path);

    // A managed-dyson always serves the browser SPA (the http controller in
    // the config above), which answers MCP `elicitation/create` prompts. Turn
    // the capability on here at boot — not only inside `HttpController::run`
    // (controller/http/mod.rs) — so it is set process-wide before any worker,
    // controller task, or agent turn runs. The http controller sets the same
    // flag, but that call is subject to start-ordering: the concurrently
    // spawned telegram controller or the state-sync worker below can drive an
    // agent turn (and evaluate the pentester preflight gate) before the http
    // task reaches its own `enable_ui`. Setting it here, synchronously and
    // before those spawns, makes the elicitation UI a deterministic property
    // of the deployment. Idempotent `AtomicBool` store, so the later call is a
    // harmless no-op.
    dyson::skill::mcp::elicitation::enable_ui();

    dyson::swarm_state_sync::spawn_worker_with_mode(
        workspace.clone(),
        chats.clone(),
        env.cyber,
        (!env.instance_id.is_empty()).then(|| env.instance_id.clone()),
    );

    tracing::info!(
        bind = %env.bind,
        instance = %env.instance_id,
        name = %env.name,
        task_set = !env.task.is_empty(),
        "dyson swarm — starting HTTP controller"
    );

    // Swarm runs inside a Kata pod (the pod's VM IS the sandbox), so we
    // mint the bypass guard for the inner dyson — it has no OS sandbox
    // backend (bwrap / Apple Container) available.  This is the
    // structural equivalent of the operator passing
    // `--dangerous-no-sandbox` on the CLI.
    let sandbox_bypass = dyson::sandbox::sandbox_bypass_from_cli_flag(true);
    super::listen::run(Some(cfg_path), sandbox_bypass, None, None, None).await
}

/// Write the box's SSH keypair into `$HOME/.ssh`: the private key (base64
/// of an OpenSSH private key) from the 0400 secrets file, the public line
/// from `SWARM_SSH_PUBLIC_KEY`. Idempotent: never clobbers an existing key.
fn seed_ssh_key_from_env() -> std::io::Result<()> {
    let private_b64 = private_key_b64(std::env::var("SWARM_SECRETS_DIR").ok());
    if private_b64.trim().is_empty() {
        return Ok(());
    }
    let public = std::env::var("SWARM_SSH_PUBLIC_KEY").unwrap_or_default();
    // dyson runs as root in the sandbox; ssh/git read $HOME/.ssh.
    let home = std::env::var("HOME").unwrap_or_else(|_| "/root".into());
    seed_ssh_key(Path::new(&home), &private_b64, &public)
}

/// The SSH private key, base64. Swarm mounts it as a 0400 file named
/// `SWARM_SSH_PRIVATE_KEY_B64` under `SWARM_SECRETS_DIR`, so it never sits
/// in every process's env. Only that one fixed file name is read.
fn private_key_b64(secrets_dir: Option<String>) -> String {
    secrets_dir
        .map(|dir| dir.trim().to_owned())
        .filter(|dir| !dir.is_empty())
        .and_then(|dir| {
            std::fs::read_to_string(Path::new(&dir).join("SWARM_SSH_PRIVATE_KEY_B64")).ok()
        })
        .map(|value| value.trim().to_owned())
        .unwrap_or_default()
}

fn seed_ssh_key(home_dir: &Path, private_b64: &str, public: &str) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    if private_b64.trim().is_empty() {
        return Ok(());
    }
    let ssh_dir = home_dir.join(".ssh");
    let key_path = ssh_dir.join("id_ed25519");
    if key_path.exists() {
        return Ok(());
    }
    let private = B64
        .decode(private_b64.trim())
        .map_err(std::io::Error::other)?;

    std::fs::create_dir_all(&ssh_dir)?;
    std::fs::set_permissions(&ssh_dir, std::fs::Permissions::from_mode(0o700))?;
    std::fs::write(&key_path, &private)?;
    std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600))?;
    if !public.trim().is_empty() {
        let pub_path = ssh_dir.join("id_ed25519.pub");
        let mut body = public.trim_end().to_owned();
        body.push('\n');
        std::fs::write(&pub_path, body)?;
        std::fs::set_permissions(&pub_path, std::fs::Permissions::from_mode(0o644))?;
    }
    Ok(())
}

fn build_identity_md(name: &str, instance_id: &str, task: &str) -> String {
    if looks_like_full_identity_doc(task) {
        return task.to_owned();
    }
    let mut body = String::from("# Identity\n\n");
    if !name.is_empty() {
        body.push_str(&format!("Name: {name}\n"));
    }
    if !instance_id.is_empty() {
        body.push_str(&format!("Swarm instance id: {instance_id}\n"));
    }
    if !task.is_empty() {
        body.push_str(&format!("\n## Mission\n\n{task}\n"));
    }
    body
}

fn looks_like_full_identity_doc(body: &str) -> bool {
    let trimmed = body.trim_start();
    trimmed.starts_with("# IDENTITY.md") || trimmed.starts_with("# Identity")
}

/// Inputs threaded into `build_swarm_config`.  Borrowed strings keep
/// the call site free of clones; the function returns a fresh JSON
/// value so the caller owns it for serialisation.
struct SwarmConfigInputs<'a> {
    bind: &'a str,
    /// Empty when `dyson swarm` is in template-warmup mode (no swarm
    /// proxy URL injected yet) — provider blocks fall back to direct
    /// OpenAI / OpenRouter endpoints with the placeholder api_key.
    proxy_url: &'a str,
    api_key: &'a str,
    model_id: &'a str,
    workspace_str: &'a str,
    chats_str: &'a str,
    instance_id: &'a str,
    auth_block: serde_json::Value,
    /// Builtin-tool allowlist parsed from `SWARM_TOOLS`.  `None` ⇒ omit
    /// the `skills` block (loader interprets as "all builtins").
    /// `Some(&[])` ⇒ write an explicit empty `tools: []` so the loader
    /// registers zero builtins.  `Some(&[..])` ⇒ register exactly those.
    tools: Option<&'a [String]>,
    /// True when booted with `SWARM_CYBER=1`.
    cyber: bool,
}

/// Render the dyson.json body for a swarm-mode boot.  Pure — no
/// filesystem or env access — so it's directly testable.
fn build_swarm_config(inputs: SwarmConfigInputs<'_>) -> serde_json::Value {
    let chat_block = if inputs.proxy_url.is_empty() {
        json!({
            "type": "openai",
            "api_key": inputs.api_key,
            "models": [inputs.model_id]
        })
    } else {
        json!({
            "type": "openai",
            "base_url": swarm_provider_base_url(inputs.proxy_url),
            "api_key": inputs.api_key,
            "models": [inputs.model_id]
        })
    };

    if inputs.cyber {
        let mut cyber_block = json!({ "enabled": true });
        if !inputs.instance_id.is_empty() {
            cyber_block["instance_id"] = json!(inputs.instance_id);
        }
        return json!({
            "config_version": dyson::config::CONFIG_VERSION,
            "providers": {
                "openrouter": chat_block,
            },
            "agent": { "provider": "openrouter" },
            "controllers": [
                {
                    "type": "http",
                    "bind": inputs.bind,
                    "auth": inputs.auth_block,
                    "dangerous_no_tls": true
                }
            ],
            "sandbox": { "cedar": { "mode": "audit" } },
            "workspace": { "connection_string": inputs.workspace_str },
            "chat_history": {
                "backend": "disk",
                "connection_string": inputs.chats_str
            },
            "cyber": cyber_block
        });
    }

    // Image generation provider — a second openrouter-typed entry
    // dedicated to the `image_generate` tool.  It rides the same
    // `<proxy_base>/openrouter` swarm proxy as chat (so we don't need
    // a second API key), but `image_generate.rs` dispatches on
    // `provider_type`: only `LlmProvider::OpenRouter` and `Gemini`
    // are wired for image generation today.  Keeping it as a separate
    // provider entry leaves the chat path's `type: openai` exactly as
    // it was — switching the chat type to `openrouter` would change
    // which `LlmClient` builds (`OpenRouterClient` ignores `base_url`
    // so the swarm proxy hop would silently disappear).
    let image_block = if inputs.proxy_url.is_empty() {
        None
    } else {
        Some(json!({
            "type": "openrouter",
            "base_url": swarm_provider_base_url(inputs.proxy_url),
            "api_key": inputs.api_key,
            "models": [DEFAULT_IMAGE_MODEL]
        }))
    };

    let mut providers = json!({
        "openrouter": chat_block,
        (CHATGPT_SUBSCRIPTION_PROVIDER): {
            "type": "codex",
            "models": dyson::subscription_models::CHATGPT,
        },
        (CLAUDE_SUBSCRIPTION_PROVIDER): {
            "type": "claude-code",
            "models": dyson::subscription_models::CLAUDE,
        }
    });
    let mut agent = json!({ "provider": "openrouter" });
    if let Some(block) = image_block {
        providers[IMAGE_PROVIDER_NAME] = block;
        agent["image_generation_provider"] = json!(IMAGE_PROVIDER_NAME);
        agent["image_generation_model"] = json!(DEFAULT_IMAGE_MODEL);
    }

    // `skills` is omitted unless the operator supplied an allowlist via
    // `SWARM_TOOLS`.  The dyson loader treats an absent `skills` block
    // (or an absent `skills.builtin`) as "wire every builtin tool"; an
    // EXPLICIT `"builtin": { "tools": [...] }` is parsed as that exact
    // set, and `"tools": []` as zero builtins.  Earlier versions of
    // this writer emitted the explicit empty array unconditionally and
    // shipped every dyson swarm instance toolless — bash, read_file,
    // image_generate, the lot, all silently absent.  Omitting the key
    // is the correct way to say "give me the defaults".
    let telegram_controller = json!({
        "type": "telegram",
        "mode": "webhook",
        "allow_all_chats": true,
        "proxy": {
            "base_url": telegram_proxy_base_url(inputs.proxy_url, inputs.instance_id),
            "file_base_url": telegram_proxy_file_base_url(inputs.proxy_url, inputs.instance_id),
            "bearer": inputs.api_key
        }
    });

    let mut cfg = json!({
        "config_version": dyson::config::CONFIG_VERSION,
        "providers": providers,
        "agent": agent,
        "controllers": [
            {
                "type": "http",
                "bind": inputs.bind,
                "auth": inputs.auth_block,
                "dangerous_no_tls": true
            },
            telegram_controller
        ],
        // Audit-only Cedar over every tool call, on the default policies.
        // There is no OS sandbox in the pod, so this is the only per-call
        // record of what the agent tried that policy would refuse.
        "sandbox": { "cedar": { "mode": "audit" } },
        "workspace": { "connection_string": inputs.workspace_str },
        "chat_history": {
            "backend": "disk",
            "connection_string": inputs.chats_str
        }
    });
    if let Some(tools) = inputs.tools {
        cfg["skills"] = json!({ "builtin": { "tools": tools } });
    }
    cfg
}

/// Build the `providers.openrouter.base_url` value that lands in dyson.json.
///
/// `OpenAiCompatClient` appends `/v1/chat/completions` to whatever
/// `base_url` it sees, so this helper deliberately stops at `/openrouter`.
/// A base ending in `/v1` doubles up to `/openrouter/v1/v1/...`, routes to
/// OR's marketing site, and dyson surfaces the resulting non-200 as a
/// generic "upstream HTTP error" — the bug pinned by the regression test
/// `swarm_provider_base_url_has_no_trailing_v1`.
fn swarm_provider_base_url(proxy_url: &str) -> String {
    format!("{}/openrouter", proxy_url.trim_end_matches('/'))
}

fn swarm_proxy_origin(proxy_url: &str) -> String {
    let base = proxy_url.trim_end_matches('/');
    base.strip_suffix("/llm").unwrap_or(base).to_owned()
}

fn telegram_proxy_base_url(proxy_url: &str, instance_id: &str) -> String {
    let origin = swarm_proxy_origin(proxy_url);
    if origin.is_empty() || instance_id.is_empty() {
        return String::new();
    }
    format!("{origin}/v1/proxy/telegram/{instance_id}")
}

fn telegram_proxy_file_base_url(proxy_url: &str, instance_id: &str) -> String {
    let origin = swarm_proxy_origin(proxy_url);
    if origin.is_empty() || instance_id.is_empty() {
        return String::new();
    }
    format!("{origin}/v1/proxy/telegram/{instance_id}/file")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_identity_md_wraps_plain_task() {
        let s = build_identity_md("Bob", "u1", "Watch PRs.");
        assert!(s.contains("Name: Bob"));
        assert!(s.contains("Swarm instance id: u1"));
        assert!(s.contains("## Mission\n\nWatch PRs."));
    }

    #[test]
    fn build_identity_md_keeps_full_identity_doc_exact() {
        let full = "# IDENTITY.md — Who Am I?\n\n- **Name:** axelrod";
        assert_eq!(build_identity_md("Bob", "u1", full), full);
    }

    #[test]
    fn seeds_ssh_key_with_strict_perms_and_never_clobbers() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        let pem = "-----BEGIN OPENSSH PRIVATE KEY-----\nabc\n-----END OPENSSH PRIVATE KEY-----\n";
        let b64 = B64.encode(pem.as_bytes());

        seed_ssh_key(home.path(), &b64, "ssh-ed25519 AAAA dyson-i1").unwrap();
        let key = home.path().join(".ssh/id_ed25519");
        assert_eq!(std::fs::read(&key).unwrap(), pem.as_bytes());
        assert_eq!(
            std::fs::read_to_string(home.path().join(".ssh/id_ed25519.pub")).unwrap(),
            "ssh-ed25519 AAAA dyson-i1\n"
        );
        assert_eq!(
            std::fs::metadata(&key).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::metadata(home.path().join(".ssh"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );

        // Idempotent: a second seed with a different key does not overwrite.
        seed_ssh_key(home.path(), &B64.encode(b"OTHER"), "ssh-ed25519 ZZZ x").unwrap();
        assert_eq!(std::fs::read(&key).unwrap(), pem.as_bytes());
    }

    #[test]
    fn private_key_is_read_from_the_secrets_file() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path().to_str().unwrap().to_owned();
        // No dir: nothing.
        assert_eq!(private_key_b64(None), "");
        // Dir without the file: nothing.
        assert_eq!(private_key_b64(Some(d.clone())), "");
        std::fs::write(dir.path().join("SWARM_SSH_PRIVATE_KEY_B64"), "ZmlsZQ==\n").unwrap();
        // Trimmed file contents.
        assert_eq!(private_key_b64(Some(d)), "ZmlsZQ==");
    }

    #[test]
    fn seed_ssh_key_skips_without_private_key() {
        let home = tempfile::tempdir().unwrap();
        seed_ssh_key(home.path(), "   ", "ssh-ed25519 AAAA x").unwrap();
        assert!(!home.path().join(".ssh/id_ed25519").exists());
    }

    #[test]
    fn swarm_provider_base_url_has_no_trailing_v1() {
        // The contract: swarm's /llm proxy URL gets one provider segment
        // appended.  `OpenAiCompatClient::stream` then appends
        // `/v1/chat/completions` itself.  Adding `/v1` here would
        // double it up.
        assert_eq!(
            swarm_provider_base_url("https://dyson.example.com/llm"),
            "https://dyson.example.com/llm/openrouter"
        );
    }

    #[test]
    fn swarm_provider_base_url_strips_trailing_slash() {
        assert_eq!(
            swarm_provider_base_url("https://dyson.example.com/llm/"),
            "https://dyson.example.com/llm/openrouter"
        );
    }

    fn cfg_with_proxy() -> serde_json::Value {
        build_swarm_config(SwarmConfigInputs {
            bind: "0.0.0.0:80",
            proxy_url: "https://dyson.example.com/llm",
            api_key: "swarm-token",
            model_id: "anthropic/claude-sonnet-4-5",
            workspace_str: "/var/lib/dyson/workspace",
            chats_str: "/var/lib/dyson/chats",
            instance_id: "inst-1",
            auth_block: json!({ "type": "dangerous_no_auth" }),
            tools: None,
            cyber: false,
        })
    }

    #[test]
    fn swarm_config_registers_openrouter_image_provider_by_default() {
        // The swarm-mode dyson.json must auto-wire the image_generate
        // tool to OpenRouter through the same /llm proxy as chat — so
        // any deployed instance can produce images out of the box,
        // without operators editing per-instance config.
        let cfg = cfg_with_proxy();
        let img = &cfg["providers"]["openrouter-image"];
        assert_eq!(img["type"], "openrouter");
        assert_eq!(img["base_url"], "https://dyson.example.com/llm/openrouter");
        assert_eq!(img["models"][0], "google/gemini-3-pro-image-preview");

        let agent = &cfg["agent"];
        assert_eq!(agent["provider"], "openrouter");
        assert_eq!(agent["image_generation_provider"], "openrouter-image");
        assert_eq!(
            agent["image_generation_model"],
            "google/gemini-3-pro-image-preview"
        );
    }

    #[test]
    fn swarm_config_offers_chatgpt_subscription_through_codex() {
        let cfg = cfg_with_proxy();
        let provider = &cfg["providers"][CHATGPT_SUBSCRIPTION_PROVIDER];
        assert_eq!(provider["type"], "codex");
        assert_eq!(
            provider["models"],
            serde_json::json!([
                "gpt-5.6-sol",
                "gpt-5.6-terra",
                "gpt-5.6-luna",
                "gpt-5.5",
                "gpt-5.4",
                "gpt-5.4-mini",
                "gpt-5.3-codex-spark"
            ])
        );
        assert_eq!(cfg["agent"]["provider"], "openrouter");
    }

    #[test]
    fn swarm_config_offers_claude_subscription_through_native_cli() {
        let cfg = cfg_with_proxy();
        let provider = &cfg["providers"][CLAUDE_SUBSCRIPTION_PROVIDER];
        assert_eq!(provider["type"], "claude-code");
        assert_eq!(
            provider["models"],
            serde_json::json!([
                "claude-fable-5",
                "claude-opus-4-8",
                "claude-sonnet-4-6",
                "claude-haiku-4-5"
            ])
        );
        assert_eq!(cfg["agent"]["provider"], "openrouter");
    }

    #[test]
    fn managed_image_installs_subscription_clis_and_keeps_config_on_tmpfs() {
        let dockerfile = include_str!("../../../../Dockerfile");
        let entrypoint = include_str!("../../../../deploy/swarm-entrypoint.sh");
        assert!(dockerfile.contains("ARG CODEX_CLI_VERSION=0.146.0"));
        assert!(dockerfile.contains("@openai/codex@${CODEX_CLI_VERSION}"));
        assert!(dockerfile.contains("@anthropic-ai/claude-code@${CLAUDE_CODE_VERSION}"));
        assert!(dockerfile.contains("playwright install --with-deps chromium-headless-shell"));
        assert!(dockerfile.contains("codex mount curl ncat"));
        assert!(dockerfile.contains("swarm-entrypoint.sh"));
        assert!(entrypoint.contains("/dev/shm/dyson-subscriptions"));
        assert!(entrypoint.contains("stat -f -c %T"));
        assert!(entrypoint.contains("export CODEX_HOME="));
        assert!(entrypoint.contains("export CLAUDE_CONFIG_DIR="));
        assert!(entrypoint.contains("cli_auth_credentials_store = \"file\""));
    }

    #[test]
    fn swarm_config_chat_provider_unchanged_after_image_wiring() {
        // Belt-and-braces: adding the second provider entry must not
        // perturb the chat shape — `type: openai`, base_url stops at
        // /openrouter, the configured chat model is the only entry in
        // models[].  These bits are exactly what previous regressions
        // pinned (`swarm_provider_base_url_has_no_trailing_v1`,
        // `create_pushes_proxy_base_without_trailing_v1`).
        let cfg = cfg_with_proxy();
        let chat = &cfg["providers"]["openrouter"];
        assert_eq!(chat["type"], "openai");
        assert_eq!(chat["base_url"], "https://dyson.example.com/llm/openrouter");
        assert_eq!(chat["models"], json!(["anthropic/claude-sonnet-4-5"]));
        assert_eq!(chat["api_key"], "swarm-token");
    }

    #[test]
    fn swarm_config_turns_on_cedar_in_audit_mode() {
        let cfg = cfg_with_proxy();
        assert_eq!(cfg["sandbox"], json!({ "cedar": { "mode": "audit" } }));
    }

    #[test]
    fn swarm_config_omits_skills_block_to_inherit_all_builtin_tools() {
        // Regression for "the agent has no tools".  An explicit
        // `skills.builtin = { tools: [] }` block is parsed by the
        // dyson loader as "register zero builtin tools" — the agent
        // boots without bash, read_file, image_generate, anything.
        // Omitting the skills key entirely is the only way to inherit
        // the full builtin toolbox on a swarm-managed dyson.
        let cfg = cfg_with_proxy();
        assert!(
            cfg.get("skills").is_none(),
            "swarm config must NOT carry a skills key — that triggers the \
             loader's explicit-empty-array branch and ships a toolless dyson"
        );
    }

    #[test]
    fn swarm_config_pins_chat_history_inside_dyson_home() {
        let cfg = cfg_with_proxy();
        assert_eq!(cfg["chat_history"]["backend"], "disk");
        assert_eq!(
            cfg["chat_history"]["connection_string"],
            "/var/lib/dyson/chats"
        );
    }

    #[test]
    fn swarm_config_in_warmup_mode_has_no_image_provider() {
        // No proxy URL ⇒ template-warmup boot.  Image generation is
        // pointless until the per-instance proxy URL is patched in,
        // and a `type: openrouter` block with a placeholder api_key
        // pointing at api.openrouter.ai would 401 noisily.  Skip it.
        let cfg = build_swarm_config(SwarmConfigInputs {
            bind: "0.0.0.0:80",
            proxy_url: "",
            api_key: dyson::controller::WARMUP_PLACEHOLDER,
            model_id: dyson::controller::WARMUP_PLACEHOLDER,
            workspace_str: "/var/lib/dyson/workspace",
            chats_str: "/var/lib/dyson/chats",
            instance_id: "",
            auth_block: json!({ "type": "dangerous_no_auth" }),
            tools: None,
            cyber: false,
        });
        assert!(cfg["providers"]["openrouter-image"].is_null());
        assert!(cfg["agent"]["image_generation_provider"].is_null());
        assert!(cfg["agent"]["image_generation_model"].is_null());
    }

    #[test]
    fn swarm_config_writes_explicit_tool_allowlist_when_supplied() {
        // When swarm passes a `SWARM_TOOLS` allowlist, the swarm-mode
        // config writer must emit `skills.builtin.tools = [..]` so the
        // dyson loader registers exactly that subset.  Previously the
        // writer ignored the env var and always shipped every builtin,
        // which is what operators were seeing in production.
        let tools = vec!["bash".to_string(), "read_file".to_string()];
        let cfg = build_swarm_config(SwarmConfigInputs {
            bind: "0.0.0.0:80",
            proxy_url: "https://dyson.example.com/llm",
            api_key: "swarm-token",
            model_id: "anthropic/claude-sonnet-4-5",
            workspace_str: "/var/lib/dyson/workspace",
            chats_str: "/var/lib/dyson/chats",
            instance_id: "inst-1",
            auth_block: json!({ "type": "dangerous_no_auth" }),
            tools: Some(&tools),
            cyber: false,
        });
        assert_eq!(
            cfg["skills"]["builtin"]["tools"],
            json!(["bash", "read_file"])
        );
    }

    #[test]
    fn swarm_config_writes_empty_tool_list_for_zero_tools() {
        // Operator picked zero tools: emit `skills.builtin.tools = []`,
        // which the loader's explicit-empty-array branch reads as
        // "register no builtins".  Distinct from the omitted-skills
        // case, which means "all builtins".
        let cfg = build_swarm_config(SwarmConfigInputs {
            bind: "0.0.0.0:80",
            proxy_url: "https://dyson.example.com/llm",
            api_key: "swarm-token",
            model_id: "anthropic/claude-sonnet-4-5",
            workspace_str: "/var/lib/dyson/workspace",
            chats_str: "/var/lib/dyson/chats",
            instance_id: "inst-1",
            auth_block: json!({ "type": "dangerous_no_auth" }),
            tools: Some(&[]),
            cyber: false,
        });
        assert_eq!(cfg["skills"]["builtin"]["tools"], json!([]));
    }

    #[test]
    fn cyber_swarm_config_omits_subscriptions_image_and_telegram() {
        let cfg = build_swarm_config(SwarmConfigInputs {
            bind: "0.0.0.0:80",
            proxy_url: "https://dyson.example.com/llm",
            api_key: "swarm-token",
            model_id: "swarm-cyber",
            workspace_str: "/workspace",
            chats_str: "/var/lib/dyson/chats",
            instance_id: "inst-cyber",
            auth_block: json!({ "type": "dangerous_no_auth" }),
            tools: Some(&["bash".to_string()]),
            cyber: true,
        });
        assert_eq!(cfg["cyber"]["enabled"], true);
        assert_eq!(cfg["cyber"]["instance_id"], "inst-cyber");
        assert!(cfg["providers"]["openrouter"].is_object());
        assert!(cfg["providers"][CHATGPT_SUBSCRIPTION_PROVIDER].is_null());
        assert!(cfg["providers"][CLAUDE_SUBSCRIPTION_PROVIDER].is_null());
        assert!(cfg["providers"][IMAGE_PROVIDER_NAME].is_null());
        assert!(cfg["agent"]["image_generation_provider"].is_null());
        assert!(cfg["agent"]["image_generation_model"].is_null());
        assert!(cfg["skills"].is_null());
        let controllers = cfg["controllers"].as_array().unwrap();
        assert_eq!(controllers.len(), 1);
        assert_eq!(controllers[0]["type"], "http");
        assert_eq!(cfg["workspace"]["connection_string"], "/workspace");
        assert_eq!(
            cfg["chat_history"]["connection_string"],
            "/var/lib/dyson/chats"
        );
    }
}

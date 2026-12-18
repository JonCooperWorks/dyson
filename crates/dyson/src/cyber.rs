//! Dyson Cyber runtime wiring and trust-boundary policy inside `crates/dyson`.
//!
//! This module is the single source of truth for:
//! - Cyber mode boot detection (`SWARM_CYBER=1`);
//! - The cyber tool allowlist enforced at BOTH registration and dispatch;
//! - Cyber workspace read-path confinement (so read-only code-intelligence
//!   tools can never escape `/workspace` or read `.glitch-ledger`,
//!   `kb/ledger`, `kb/testing`, `kb/glitch`, `/var/lib/dyson`, `/run/glitch`,
//!   or `/var/run/dyson/identity/token`);
//! - `CyberRuntime`: owns `Runs`, `LedgerService`, `Terminals`,
//!   `PeerClassifier`, the loopback forwarder `UpstreamState`, launcher
//!   env/MCP file updates, per-chat investigation bindings, and per-chat
//!   operator-approved engagement boundaries.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use dyson_common::contracts::ENV_CYBER;
use dyson_cyber::identity::UpstreamState;
use dyson_cyber::launcher_env::{
    LauncherEnvConfig, forwarder_llm_url, forwarder_origin, normalize_swarm_llm_upstream,
    write_launcher_env, write_mcp_servers,
};
use dyson_cyber::ledger::{
    LedgerService, MirrorSource, OVERRIDE_AFTER, SessionLookup, Settings as LedgerSettings,
    ledger_session_id,
};
use dyson_cyber::operator::PeerClassifier;
use dyson_cyber::runs::Runs;
use dyson_cyber::terminal::{Terminals, default_shell};
use dyson_cyber::tools::{SessionGrants, all as all_harnesses};
use dyson_cyber_ledger::SessionFact;
use dyson_persistence::ChatHistory;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::Settings;

/// Harness record key persisting a conversation's `(user_id, investigation)`
/// binding in `ChatHistory`.
pub const CYBER_BINDING_RECORD: &str = "cyber_binding";
/// Harness record key persisting operator-approved engagement boundaries
/// (exact lowercase host -> normalized boundary JSON) in `ChatHistory`.
pub const CYBER_BOUNDARIES_RECORD: &str = "cyber_boundaries";

/// Read-only code-intelligence built-in tools permitted in cyber mode.
pub const CYBER_BUILTIN_TOOLS: &[&str] = &[
    "read_file",
    "list_files",
    "search_files",
    "ast_describe",
    "ast_query",
    "attack_surface_analyzer",
    "taint_trace",
    "exploit_builder",
    "dependency_scan",
];

/// Built-in subagent / orchestrator tools permitted in cyber mode.
/// `security_engineer` stays (inheriting ONLY `CYBER_BUILTIN_TOOLS` +
/// `planner`, never `bash`/`coder`/`edit_file`); `pentester` is forbidden.
pub const CYBER_SUBAGENT_TOOLS: &[&str] = &["security_engineer", "planner"];

/// The 8 structured cyber testing harness tools.
pub const CYBER_HARNESS_TOOLS: &[&str] = &[
    "strix_scan",
    "mantis_review",
    "source_scan",
    "openhack",
    "surface_map",
    "api_test",
    "image_scan",
    "write_report",
];

/// The 3 read-only run inspection tools.
pub const CYBER_RUN_TOOLS: &[&str] = &["list_runs", "read_run_report", "read_run_output"];

/// The 17 parent-agent Board tools (`request_run` is attached-analyst only).
pub const CYBER_BOARD_TOOLS: &[&str] = &[
    "board_status",
    "search_board",
    "read_thread",
    "read_event",
    "read_updates",
    "list_findings",
    "list_tasks",
    "post",
    "create_task",
    "claim_task",
    "renew_task",
    "complete_task",
    "release_task",
    "create_finding",
    "add_evidence",
    "propose_status",
    "review_finding",
];

/// Tools explicitly forbidden in cyber mode regardless of any config push or
/// MCP server name. Checked before the allowlist so no remote MCP server can
/// shadow a dangerous tool name.
pub const CYBER_FORBIDDEN_TOOLS: &[&str] = &[
    "bash",
    "write_file",
    "edit_file",
    "bulk_edit",
    "workspace",
    "skill_create",
    "skill_marketplace",
    "send_file",
    "web_fetch",
    "web_search",
    "image_generate",
    "speak",
    "pentester",
    "coder",
    "researcher",
    "verifier",
    "dependency_review",
    "request_run",
    "advisor",
    "task_control",
    "request_human_input",
    "export_conversation",
    "load_skill",
    "memory_search",
    "kb_search",
    "kb_status",
    "artifacts",
];

/// Whether the process booted with `SWARM_CYBER=1`.
pub fn is_cyber_env_enabled() -> bool {
    std::env::var(ENV_CYBER).ok().as_deref() == Some("1")
}

/// Whether `name` is in the static built-in / subagent / cyber tool allowlist.
pub fn is_cyber_static_tool_allowed(name: &str) -> bool {
    CYBER_BUILTIN_TOOLS.contains(&name)
        || CYBER_SUBAGENT_TOOLS.contains(&name)
        || CYBER_HARNESS_TOOLS.contains(&name)
        || CYBER_RUN_TOOLS.contains(&name)
        || CYBER_BOARD_TOOLS.contains(&name)
}

/// Whether `name` may be registered or dispatched in cyber mode, given the
/// set of remote HTTP MCP tool names explicitly registered at startup/reload.
pub fn is_cyber_tool_allowed(name: &str, remote_http_mcp_tools: &HashSet<String>) -> bool {
    if CYBER_FORBIDDEN_TOOLS.contains(&name) || name.starts_with("skill_") {
        return false;
    }
    is_cyber_static_tool_allowed(name) || remote_http_mcp_tools.contains(name)
}

/// Enforce strict workspace read confinement in cyber mode.
///
/// In Swarm mode `SandboxBypassGuard` is active, which normally skips
/// `ToolContext::resolve_path` confinement. In Cyber mode the container runs
/// as root with `dockerd`, `/var/lib/dyson/dyson.json`, `/run/glitch/*`,
/// `/var/run/dyson/identity/token`, and multi-user `/workspace/kb/ledger` on
/// disk — so read-only code-intelligence tools must stay strictly inside
/// `workspace`, with no hidden components (`.*`) and no direct reads of
/// `kb/ledger`, `kb/testing`, or `kb/glitch`.
pub fn validate_cyber_read_path(workspace: &Path, resolved: &Path) -> Result<(), String> {
    let ws = workspace
        .canonicalize()
        .unwrap_or_else(|_| workspace.to_path_buf());
    let rel = resolved.strip_prefix(&ws).map_err(|_| {
        format!(
            "cyber workspace confinement: path '{}' is outside '{}'",
            resolved.display(),
            ws.display()
        )
    })?;
    let mut parts = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(s) => {
                let text = s.to_string_lossy();
                if text.starts_with('.') {
                    return Err(format!(
                        "cyber workspace confinement: hidden path component '{text}' is not readable"
                    ));
                }
                parts.push(text.into_owned());
            }
            Component::CurDir => {}
            _ => {
                return Err("cyber workspace confinement: invalid path component".into());
            }
        }
    }
    if parts.len() >= 2
        && parts[0] == "kb"
        && matches!(parts[1].as_str(), "ledger" | "testing" | "glitch")
    {
        return Err(format!(
            "cyber workspace confinement: 'kb/{}' is not directly readable (use the structured run or Board tools)",
            parts[1]
        ));
    }
    Ok(())
}

/// Process-wide upstream state shared between `dyson swarm`'s loopback
/// identity forwarder (`127.0.0.1:6081`) and `/api/admin/configure`.
static FORWARDER_UPSTREAM: OnceLock<UpstreamState> = OnceLock::new();

pub fn global_forwarder_upstream() -> UpstreamState {
    FORWARDER_UPSTREAM
        .get_or_init(UpstreamState::default)
        .clone()
}

/// Spawn the loopback identity forwarder (`127.0.0.1:6081` by default) in the
/// background if `bind_addr` is set. Returns the normalized bind address string.
pub fn spawn_identity_forwarder(bind_addr: &str, initial_proxy_url: Option<&str>) {
    let upstream = global_forwarder_upstream();
    if let Some(raw) = initial_proxy_url
        && let Some(norm) = normalize_swarm_llm_upstream(raw)
    {
        upstream.set(Some(norm));
    }
    let addr: std::net::SocketAddr = match bind_addr.parse() {
        Ok(a) => a,
        Err(error) => {
            tracing::error!(%error, bind = bind_addr, "cyber: invalid identity forwarder bind address");
            return;
        }
    };
    let fwd = Arc::new(dyson_cyber::identity::guest(upstream));
    tokio::spawn(async move {
        if let Err(error) = dyson_cyber::identity::serve(addr, fwd).await {
            tracing::error!(%error, %addr, "cyber: identity forwarder exited");
        }
    });
}

/// Conversation-to-investigation binding recorded when an operator files a
/// Dyson conversation into a Board investigation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatBinding {
    pub user_id: String,
    pub investigation: String,
}

/// Shared cyber subsystem state attached to `HttpState` and `CyberSkill` when
/// cyber mode is enabled.
pub struct CyberRuntime {
    pub workspace: PathBuf,
    pub runs: Arc<Runs>,
    pub ledger: Arc<LedgerService>,
    pub terminals: Arc<Terminals>,
    pub peer_classifier: Arc<PeerClassifier>,
    pub upstream: UpstreamState,
    pub launcher_env_path: PathBuf,
    pub mcp_config_path: PathBuf,
    pub forwarder_bind: String,
    pub instance_id: Mutex<Option<String>>,
    pub chat_bindings: Arc<Mutex<HashMap<String, ChatBinding>>>,
    pub chat_boundaries: Arc<Mutex<HashMap<String, BTreeMap<String, Value>>>>,
}

impl CyberRuntime {
    /// Start the cyber runtime subsystems from `settings`.
    pub async fn start(
        settings: &Settings,
        mirror_source: Option<MirrorSource>,
        peer_classifier: Option<PeerClassifier>,
    ) -> dyson_core::error::Result<Arc<Self>> {
        let workspace = crate::util::resolve_tilde(settings.workspace.connection_string.expose());
        let runs_dir = settings.cyber.runs_dir(&workspace);
        let ledger_dir = settings.cyber.ledger_dir(&workspace);
        let ledger_state_dir = settings.cyber.ledger_state_dir(&workspace);
        let ledger_socket = settings.cyber.ledger_socket();
        let ledger_cap_dir = settings.cyber.ledger_cap_dir();
        let launcher_env_path = settings.cyber.launcher_env_path();
        let mcp_config_path = settings.cyber.mcp_config_path();
        let forwarder_bind = settings
            .cyber
            .identity_forward_bind()
            .unwrap_or_else(|| dyson_cyber::launcher_env::DEFAULT_FORWARDER_BIND.to_owned());

        let mut runs = Runs::new(&runs_dir, all_harnesses())
            .map_err(|e| dyson_core::error::DysonError::Config(format!("cyber runs init: {e}")))?
            .with_launcher_files(&launcher_env_path, &mcp_config_path);
        if let Some(dir) = &settings.cyber.launchers_dir {
            runs = runs.with_launchers(Some(PathBuf::from(dir)));
        }
        let runs = Arc::new(runs);

        let chat_bindings: Arc<Mutex<HashMap<String, ChatBinding>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let session_lookup: SessionLookup = {
            let bindings = Arc::clone(&chat_bindings);
            Arc::new(move |sid: &str| {
                let guard = bindings.lock().unwrap_or_else(|e| e.into_inner());
                guard
                    .iter()
                    .find(|(chat_id, _)| {
                        ledger_session_id(chat_id) == sid || chat_id.as_str() == sid
                    })
                    .map(|(_, b)| SessionFact {
                        user_id: Some(b.user_id.clone()),
                        investigation: Some(b.investigation.clone()),
                    })
            })
        };

        let instance_id = settings
            .cyber
            .instance_id
            .clone()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                std::env::var(dyson_common::state_sync::ENV_INSTANCE_ID)
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            });

        let ledger = LedgerService::start(
            LedgerSettings {
                root: ledger_dir,
                state_dir: ledger_state_dir,
                instance_id: instance_id.clone(),
                boot_id_file: PathBuf::from("/proc/sys/kernel/random/boot_id"),
                socket: ledger_socket,
                cap_dir: ledger_cap_dir,
                mirror_source,
                session_lookup: Some(session_lookup),
                override_after: OVERRIDE_AFTER,
                import_every: Duration::from_secs(5),
                mirror_every: Duration::from_secs(5),
            },
            Arc::clone(&runs),
            workspace.join("kb/glitch"),
        )
        .await;

        let terminals = Arc::new(Terminals::new(default_shell(), &workspace));
        let peer_classifier = Arc::new(
            peer_classifier
                .unwrap_or_else(|| PeerClassifier::new(settings.cyber.peer_routes_path())),
        );
        let upstream = global_forwarder_upstream();

        Ok(Arc::new(Self {
            workspace,
            runs,
            ledger,
            terminals,
            peer_classifier,
            upstream,
            launcher_env_path,
            mcp_config_path,
            forwarder_bind,
            instance_id: Mutex::new(instance_id),
            chat_bindings,
            chat_boundaries: Arc::new(Mutex::new(HashMap::new())),
        }))
    }

    /// Update the loopback forwarder's upstream URL and rewrite the root-only
    /// `/run/glitch/launcher.env` file (mode 0600) on boot or `/api/admin/configure`.
    pub fn update_launcher_env(
        &self,
        proxy_base: Option<&str>,
        proxy_token: Option<&str>,
        instance_id: Option<&str>,
    ) -> io::Result<()> {
        if let Some(raw) = proxy_base {
            if raw.trim().is_empty() {
                self.upstream.set(None);
            } else if let Some(norm) = normalize_swarm_llm_upstream(raw) {
                self.upstream.set(Some(norm));
            }
        }
        let resolved_id = {
            let mut slot = self.instance_id.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(id) = instance_id.filter(|s| !s.trim().is_empty()) {
                *slot = Some(id.to_owned());
            }
            slot.clone()
        };
        write_launcher_env(
            &self.launcher_env_path,
            &LauncherEnvConfig {
                proxy_url: forwarder_llm_url(&self.forwarder_bind),
                proxy_token: proxy_token
                    .map(str::trim)
                    .filter(|t| !t.is_empty())
                    .map(str::to_owned),
                instance_id: resolved_id,
            },
        )
    }

    /// Rewrite the root-only `/run/glitch/mcp-servers.json` file (mode 0600)
    /// with Swarm's HTTP MCP servers (rewriting Swarm `/mcp/` URLs onto the
    /// loopback forwarder and dropping any local stdio server).
    pub fn update_mcp_servers(&self, servers: &serde_json::Map<String, Value>) -> io::Result<()> {
        let upstream = self.upstream.get();
        let origin = forwarder_origin(&self.forwarder_bind);
        write_mcp_servers(&self.mcp_config_path, servers, upstream.as_deref(), &origin)
    }

    /// Bind `chat_id` to `(user_id, investigation)` in memory and durably in
    /// `ChatHistory` (when available), and link the session in the ledger.
    pub async fn bind_chat(
        &self,
        chat_id: &str,
        user_id: &str,
        investigation: &str,
        store: Option<&dyn ChatHistory>,
    ) {
        let binding = ChatBinding {
            user_id: user_id.to_owned(),
            investigation: investigation.to_owned(),
        };
        {
            let mut guard = self.chat_bindings.lock().unwrap_or_else(|e| e.into_inner());
            guard.insert(chat_id.to_owned(), binding.clone());
        }
        if let Some(store) = store
            && let Ok(val) = serde_json::to_value(&binding)
        {
            let _ = store.save_harness_record(chat_id, CYBER_BINDING_RECORD, &val);
        }
        self.ledger
            .link_session(user_id, investigation, chat_id)
            .await;
    }

    /// Look up `chat_id`'s investigation binding from memory, falling back to
    /// `ChatHistory` after a restart.
    pub fn chat_binding(
        &self,
        chat_id: &str,
        store: Option<&dyn ChatHistory>,
    ) -> Option<ChatBinding> {
        if let Some(b) = self
            .chat_bindings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(chat_id)
            .cloned()
        {
            return Some(b);
        }
        let store = store?;
        let val = store
            .load_harness_record(chat_id, CYBER_BINDING_RECORD)
            .ok()??;
        let binding: ChatBinding = serde_json::from_value(val).ok()?;
        self.chat_bindings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(chat_id.to_owned(), binding.clone());
        Some(binding)
    }

    /// Record an operator-approved engagement boundary for `(chat_id, host)`
    /// in memory and durably in `ChatHistory`.
    pub fn record_boundary(
        &self,
        chat_id: &str,
        host: &str,
        boundary: Value,
        store: Option<&dyn ChatHistory>,
    ) {
        let host = host.to_ascii_lowercase();
        let snapshot = {
            let mut guard = self
                .chat_boundaries
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let entry = guard.entry(chat_id.to_owned()).or_default();
            entry.insert(host, boundary);
            entry.clone()
        };
        if let Some(store) = store
            && let Ok(val) = serde_json::to_value(&snapshot)
        {
            let _ = store.save_harness_record(chat_id, CYBER_BOUNDARIES_RECORD, &val);
        }
    }

    /// Load operator-approved engagement boundaries for `chat_id`.
    pub fn boundaries_for_chat(
        &self,
        chat_id: &str,
        store: Option<&dyn ChatHistory>,
    ) -> SessionGrants {
        if let Some(map) = self
            .chat_boundaries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(chat_id)
            .cloned()
        {
            return SessionGrants { boundaries: map };
        }
        let Some(store) = store else {
            return SessionGrants::default();
        };
        let Ok(Some(val)) = store.load_harness_record(chat_id, CYBER_BOUNDARIES_RECORD) else {
            return SessionGrants::default();
        };
        let Ok(map) = serde_json::from_value::<BTreeMap<String, Value>>(val) else {
            return SessionGrants::default();
        };
        self.chat_boundaries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(chat_id.to_owned(), map.clone());
        SessionGrants { boundaries: map }
    }

    pub fn active_runs(&self) -> usize {
        self.runs.active_count()
    }

    pub fn attached_terminals(&self) -> usize {
        self.terminals.attached_clients()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cyber_allowlist_blocks_dangerous_tools_even_if_in_remote_mcp_set() {
        let mut remote = HashSet::new();
        remote.insert("github_get_file".to_owned());
        // Attempt to shadow forbidden tools via remote MCP names:
        remote.insert("bash".to_owned());
        remote.insert("write_file".to_owned());
        remote.insert("pentester".to_owned());
        remote.insert("skill_evil".to_owned());

        assert!(is_cyber_tool_allowed("strix_scan", &remote));
        assert!(is_cyber_tool_allowed("openhack", &remote));
        assert!(is_cyber_tool_allowed("list_runs", &remote));
        assert!(is_cyber_tool_allowed("board_status", &remote));
        assert!(is_cyber_tool_allowed("read_file", &remote));
        assert!(is_cyber_tool_allowed("ast_query", &remote));
        assert!(is_cyber_tool_allowed("taint_trace", &remote));
        assert!(is_cyber_tool_allowed("security_engineer", &remote));
        assert!(is_cyber_tool_allowed("github_get_file", &remote));

        for banned in [
            "bash",
            "write_file",
            "edit_file",
            "bulk_edit",
            "workspace",
            "skill_create",
            "skill_marketplace",
            "send_file",
            "web_fetch",
            "web_search",
            "image_generate",
            "speak",
            "pentester",
            "coder",
            "request_run",
            "skill_evil",
        ] {
            assert!(
                !is_cyber_tool_allowed(banned, &remote),
                "{banned} must be denied"
            );
        }
    }

    #[test]
    fn cyber_read_confinement_blocks_outside_workspace_hidden_and_ledger_paths() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("workspace");
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::create_dir_all(ws.join(".glitch-ledger")).unwrap();
        std::fs::create_dir_all(ws.join("kb/ledger")).unwrap();
        std::fs::create_dir_all(ws.join("kb/testing/run1")).unwrap();
        std::fs::create_dir_all(ws.join("kb/wiki")).unwrap();
        std::fs::write(ws.join("src/app.py"), "x = 1").unwrap();
        std::fs::write(ws.join("kb/wiki/notes.md"), "ok").unwrap();
        std::fs::write(ws.join(".glitch-ledger/replay.gen"), "gen").unwrap();
        std::fs::write(ws.join("kb/ledger/secret.jsonl"), "secret").unwrap();
        std::fs::write(ws.join("kb/testing/run1/run.json"), "{}").unwrap();
        let outside = dir.path().join("dyson.json");
        std::fs::write(&outside, "{}").unwrap();

        assert!(
            validate_cyber_read_path(&ws, &ws.join("src/app.py").canonicalize().unwrap()).is_ok()
        );
        assert!(
            validate_cyber_read_path(&ws, &ws.join("kb/wiki/notes.md").canonicalize().unwrap())
                .is_ok()
        );
        assert!(
            validate_cyber_read_path(&ws, &outside.canonicalize().unwrap()).is_err(),
            "outside workspace must be denied"
        );
        assert!(
            validate_cyber_read_path(
                &ws,
                &ws.join(".glitch-ledger/replay.gen").canonicalize().unwrap()
            )
            .is_err(),
            "hidden .glitch-ledger must be denied"
        );
        assert!(
            validate_cyber_read_path(
                &ws,
                &ws.join("kb/ledger/secret.jsonl").canonicalize().unwrap()
            )
            .is_err(),
            "kb/ledger must be denied"
        );
        assert!(
            validate_cyber_read_path(
                &ws,
                &ws.join("kb/testing/run1/run.json").canonicalize().unwrap()
            )
            .is_err(),
            "kb/testing must be denied"
        );
    }
}

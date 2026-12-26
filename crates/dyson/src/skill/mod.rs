// ===========================================================================
// Skill trait — a pluggable bundle of tools with lifecycle hooks.
//
// LEARNING OVERVIEW
//
// What this file does:
//   Defines the `Skill` trait — the primary extension point in Dyson.
//   A skill bundles related tools together with optional lifecycle hooks
//   and a system prompt fragment.  The agent loads skills at startup,
//   flattens their tools into a lookup map, and calls lifecycle hooks
//   at the right moments.
//
// Module layout:
//   mod.rs     — Skill trait (this file)
//   builtin.rs — BuiltinSkill wrapping the built-in tools (bash, etc.)
//
// Why skills instead of just tools?
//   Tools are stateless capabilities.  Skills add:
//   - **Grouping**: an MCP server provides 10 tools — they're one skill
//   - **Lifecycle**: on_load (connect to server), on_unload (disconnect)
//   - **Prompting**: skills contribute system prompt fragments so the LLM
//     knows about their tools' conventions and best practices
//   - **Hooks**: before_turn (inject context), after_tool (post-process)
//
// Skill taxonomy:
//
//   BuiltinSkill    — wraps Dyson's built-in tools (bash, read_file, etc.)
//   McpSkill        — connects to an MCP server, wraps each remote tool
//   LocalSkill      — loads a SKILL.md file that defines custom prompts/tools
//
//   The agent loop treats them all identically — it only interacts through
//   the Skill trait.  It doesn't know or care that McpSkill is backed by
//   a subprocess communicating over JSON-RPC.
//
// How skills own tools:
//
//   Skill stores:    Vec<Arc<dyn Tool>>
//   Skill exposes:   fn tools(&self) -> &[Arc<dyn Tool>]
//   Agent clones:    Arc pointers into HashMap<name, Arc<dyn Tool>>
//
//   This gives the agent O(1) lookup by tool name while skills retain
//   ownership for lifecycle management (on_unload needs to know which
//   tools to clean up).
// ===========================================================================

pub mod builtin;
pub mod cyber;
pub mod local;
pub mod mcp;
pub mod subagent;

use std::sync::Arc;

use async_trait::async_trait;

use crate::tool::{Tool, ToolOutput};
use dyson_core::error::Result;

// ---------------------------------------------------------------------------
// Skill trait
// ---------------------------------------------------------------------------

/// A pluggable bundle of tools with lifecycle management.
///
/// Implement this trait to extend Dyson with new capabilities.  At minimum,
/// provide a name and a list of tools.  Override the lifecycle hooks as
/// needed for setup, teardown, and per-turn context injection.
///
/// ## Lifecycle
///
/// ```text
/// Agent starts
///   → skill.on_load()           # connect to servers, read configs
///   → skill.tools()             # agent caches Arc<dyn Tool> refs
///   → skill.system_prompt()     # agent composes the full system prompt
///
/// Each LLM turn:
///   → skill.before_turn()       # inject ephemeral context
///   → LLM streams response
///   → for each tool call from this skill:
///       → tool.run(...)
///       → skill.after_tool(name, output)  # post-process results
///
/// Agent shuts down:
///   → skill.on_unload()         # close connections, clean up temp files
/// ```
// `#[async_trait]` emits a bare `#[must_use]` on boxed-future trait methods.
#[allow(clippy::double_must_use)]
#[async_trait]
pub trait Skill: Send + Sync {
    /// The skill's unique name, used for logging and identification.
    fn name(&self) -> &str;

    /// The tools this skill provides.
    ///
    /// Called once after `on_load()`.  Returns a slice of `Arc<dyn Tool>`
    /// — the agent clones the Arc pointers (cheap) into its flat lookup
    /// map.  The skill retains ownership of the underlying tools.
    fn tools(&self) -> &[Arc<dyn Tool>];

    /// Optional system prompt fragment.
    ///
    /// Appended to the base system prompt so the LLM knows about this
    /// skill's tools and how to use them.  Return `None` if the tool
    /// descriptions are self-explanatory.
    fn system_prompt(&self) -> Option<&str> {
        None
    }

    /// Called once when the skill is loaded.
    ///
    /// Use this for setup: connecting to MCP servers, reading skill
    /// config files, validating prerequisites.  If this returns an error,
    /// the skill is not loaded and the agent continues without it.
    async fn on_load(&mut self) -> Result<()> {
        Ok(())
    }

    /// Called after a tool from this skill executes.
    ///
    /// Receives the tool name and its output.  Use this for post-processing:
    /// logging, metrics, result augmentation.  The output is immutable here
    /// (the sandbox handles mutation); this is for observation only.
    async fn after_tool(&self, _tool_name: &str, _result: &ToolOutput) -> Result<()> {
        Ok(())
    }

    /// Called before each LLM turn.
    ///
    /// Use this to inject ephemeral context that changes between turns:
    /// refreshing auth tokens, updating time-sensitive data, or syncing
    /// external state.  Returns an optional string that the agent appends
    /// to the system prompt for that turn only.
    async fn before_turn(&self) -> Result<Option<String>> {
        Ok(None)
    }

    /// Called on agent shutdown.
    ///
    /// Clean up resources: close MCP connections, kill child processes,
    /// delete temp files.  Errors are logged but don't prevent shutdown.
    async fn on_unload(&mut self) -> Result<()> {
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Skill factory — build skills from config.
// ---------------------------------------------------------------------------

/// Create skills from settings and (optionally) workspace discovery.
///
/// Iterates `settings.skills`, constructs the appropriate Skill impl for
/// each, and calls `on_load()` to initialize them.  MCP skills connect
/// to their servers and discover tools during on_load().
///
/// When a workspace is provided, also auto-discovers skill files from
/// the workspace's `skills/` directory (Hermes-style).  Workspace skills
/// are loaded after config-defined skills.
///
/// Skills that fail to load are logged and skipped — the agent continues
/// without them.
///
/// Uses **two-phase construction** for subagent support:
///
/// 1. **Phase A**: Load all non-subagent skills (builtin, MCP, local).
///    These are the regular skills that provide tools.
///
/// 2. **Phase B**: Flatten the loaded tools from Phase A into a single
///    list, then construct SubagentSkill with those tools.  Each subagent
///    gets `Arc<dyn Tool>` clones of the parent's tools — no duplication,
///    no reconnecting to MCP servers.
///
/// This ordering avoids the chicken-and-egg problem: subagent tools need
/// the parent's tools to exist first, but they're also part of the skill
/// list that feeds the parent.
pub async fn create_skills(
    settings: &crate::config::Settings,
    workspace: Option<&dyn crate::workspace::Workspace>,
    sandbox: std::sync::Arc<dyn crate::sandbox::Sandbox>,
    workspace_arc: Option<crate::workspace::WorkspaceHandle>,
    registry: &crate::controller::ClientRegistry,
) -> Vec<Box<dyn Skill>> {
    create_skills_with_cyber(settings, workspace, sandbox, workspace_arc, registry)
        .await
        .0
}

fn build_cyber_builtin_skills() -> Vec<Box<dyn Skill>> {
    // In cyber mode the built-in tool list is strictly fixed to read-only
    // code-intelligence tools — ignore any config-pushed tool list, web
    // search, image generation, or voice settings.
    let cyber_builtins: Vec<String> = crate::cyber::CYBER_BUILTIN_TOOLS
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
    vec![
        Box::new(builtin::BuiltinSkill::new_filtered(
            None,
            None,
            None,
            None,
            &cyber_builtins,
        )),
        Box::new(cyber::CyberSkill::new()),
    ]
}

fn build_builtin_skill(
    settings: &crate::config::Settings,
    cfg: &crate::config::BuiltinSkillConfig,
) -> Box<dyn Skill> {
    let ig_provider = settings
        .agent
        .image_generation_provider
        .as_ref()
        .and_then(|name| settings.providers.get(name));
    Box::new(builtin::BuiltinSkill::new_filtered(
        settings.web_search.as_ref(),
        ig_provider,
        settings.agent.image_generation_model.as_deref(),
        crate::media::audio::VoiceClient::from_settings(settings),
        &cfg.tools,
    ))
}

fn record_cyber_mcp_tools(
    mcp_skill: &mcp::McpSkill,
    remote_http_mcp_tools: &mut std::collections::HashSet<String>,
) {
    for tool in mcp_skill.tools() {
        let raw = tool.name();
        let sanitized = crate::agent::state::provider_tool_name(raw);
        if !crate::cyber::CYBER_FORBIDDEN_TOOLS.contains(&raw)
            && !crate::cyber::CYBER_FORBIDDEN_TOOLS.contains(&sanitized.as_str())
            && !raw.starts_with("skill_")
            && !sanitized.starts_with("skill_")
        {
            remote_http_mcp_tools.insert(raw.to_owned());
            remote_http_mcp_tools.insert(sanitized);
        }
    }
}

fn is_mcp_transport_permitted(cfg: &crate::config::McpConfig, cyber_mode: bool) -> bool {
    if cyber_mode
        && matches!(
            cfg.transport,
            crate::config::McpTransportConfig::Stdio { .. }
        )
    {
        tracing::warn!(
            server = cfg.name,
            "cyber mode: refusing local stdio MCP server at skill registration"
        );
        return false;
    }
    true
}

async fn load_mcp_skill(
    cfg: &crate::config::McpConfig,
    settings: &crate::config::Settings,
    workspace_arc: Option<crate::workspace::WorkspaceHandle>,
    cyber_mode: bool,
    remote_http_mcp_tools: &mut std::collections::HashSet<String>,
) -> Option<Box<dyn Skill>> {
    if !is_mcp_transport_permitted(cfg, cyber_mode) {
        return None;
    }
    // Hand the skill the LLM context so a connected MCP server
    // can drive sampling/createMessage through dyson's model.
    let mut mcp_skill = mcp::McpSkill::new(cfg.clone())
        .with_sampling_context(settings.agent.clone(), workspace_arc);
    match mcp_skill.on_load().await {
        Ok(()) => {
            tracing::info!(
                server = cfg.name,
                tools = mcp_skill.tools().len(),
                "MCP skill loaded"
            );
            if cyber_mode {
                record_cyber_mcp_tools(&mcp_skill, remote_http_mcp_tools);
            }
            Some(Box::new(mcp_skill))
        }
        Err(e) => {
            tracing::error!(
                server = cfg.name,
                error = %e,
                "MCP skill failed to load — skipping"
            );
            None
        }
    }
}

fn load_local_skill(
    cfg: &crate::config::LocalSkillConfig,
    cyber_mode: bool,
) -> Option<Box<dyn Skill>> {
    if cyber_mode {
        tracing::warn!(
            name = cfg.name.as_str(),
            "cyber mode: refusing local skill at registration"
        );
        return None;
    }
    let path = std::path::Path::new(&cfg.path);
    match local::LocalSkill::from_dir(path) {
        Ok(skill) => {
            tracing::info!(
                name = skill.name(),
                path = cfg.path.as_str(),
                "local skill loaded"
            );
            Some(Box::new(skill))
        }
        Err(e) => {
            tracing::error!(
                name = cfg.name.as_str(),
                error = %e,
                "local skill failed to load — skipping"
            );
            None
        }
    }
}

fn discover_workspace_skills(
    workspace: &dyn crate::workspace::Workspace,
    skills: &mut Vec<Box<dyn Skill>>,
) {
    let mut skill_list: Vec<local::SkillListEntry> = Vec::new();
    for dir in workspace.skill_dirs() {
        match local::LocalSkill::from_dir(&dir) {
            Ok(skill) => {
                tracing::info!(
                    name = skill.name(),
                    path = %dir.display(),
                    "workspace skill discovered"
                );
                skill_list.push(local::SkillListEntry {
                    name: skill.name().to_string(),
                    description: skill.skill_description().to_string(),
                    slash_command: skill.slash_command().map(ToString::to_string),
                    executable: skill.executable_tool_name().is_some(),
                });
                skills.push(Box::new(skill));
            }
            Err(e) => {
                tracing::error!(
                    path = %dir.display(),
                    error = %e,
                    "workspace skill failed to load — skipping"
                );
            }
        }
    }

    // Inject the <available_skills> list into the system prompt.
    if !skill_list.is_empty() {
        skills.push(Box::new(local::SkillListSkill::new(&skill_list)));
    }
}

fn build_subagent_skill(
    settings: &crate::config::Settings,
    sandbox: std::sync::Arc<dyn crate::sandbox::Sandbox>,
    workspace_arc: Option<crate::workspace::WorkspaceHandle>,
    registry: &crate::controller::ClientRegistry,
    skills: &[Box<dyn Skill>],
    subagent_configs: Vec<crate::config::SubagentAgentConfig>,
) -> Option<Box<dyn Skill>> {
    let cyber_mode = settings.cyber.enabled;
    let allowlist = if cyber_mode {
        Some(
            crate::cyber::CYBER_SUBAGENT_TOOLS
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
        )
    } else {
        derive_subagent_allowlist(&settings.skills)
    };

    let builtin_count = subagent::builtin_subagent_configs().len();
    let mut all_subagent_configs = subagent::builtin_subagent_configs();
    if !cyber_mode {
        all_subagent_configs.extend(subagent_configs);
    }
    if let Some(allow) = allowlist.as_ref() {
        all_subagent_configs.retain(|c| allow.contains(&c.name));
    }

    let parent_tools = collect_parent_tools(skills);

    tracing::info!(
        builtin_subagents = builtin_count,
        user_subagents = all_subagent_configs.len().saturating_sub(builtin_count),
        parent_tools = parent_tools.len(),
        cyber_mode,
        "constructing subagent skill"
    );

    let subagent_skill = subagent::SubagentSkill::new(
        &all_subagent_configs,
        settings,
        sandbox,
        workspace_arc,
        &parent_tools,
        registry,
        allowlist.as_ref(),
    );

    if subagent_skill.tools().is_empty() {
        None
    } else {
        Some(Box::new(subagent_skill))
    }
}

/// Build skills and, when `settings.cyber.enabled` is true, enforce the cyber
/// registration boundary and return the set of explicitly loaded remote HTTP
/// MCP tool names for the dispatch-time allowlist.
pub async fn create_skills_with_cyber(
    settings: &crate::config::Settings,
    workspace: Option<&dyn crate::workspace::Workspace>,
    sandbox: std::sync::Arc<dyn crate::sandbox::Sandbox>,
    workspace_arc: Option<crate::workspace::WorkspaceHandle>,
    registry: &crate::controller::ClientRegistry,
) -> (Vec<Box<dyn Skill>>, std::collections::HashSet<String>) {
    let cyber_mode = settings.cyber.enabled;
    let mut skills: Vec<Box<dyn Skill>> = if cyber_mode {
        build_cyber_builtin_skills()
    } else {
        Vec::new()
    };
    let mut subagent_configs: Vec<crate::config::SubagentAgentConfig> = Vec::new();
    let mut remote_http_mcp_tools: std::collections::HashSet<String> =
        std::collections::HashSet::new();

    // -- Phase A: Load non-subagent skills --
    for config in &settings.skills {
        match config {
            crate::config::SkillConfig::Builtin(cfg) => {
                if !cyber_mode {
                    skills.push(build_builtin_skill(settings, cfg));
                }
            }
            crate::config::SkillConfig::Mcp(cfg) => {
                if let Some(skill) = load_mcp_skill(
                    cfg,
                    settings,
                    workspace_arc.clone(),
                    cyber_mode,
                    &mut remote_http_mcp_tools,
                )
                .await
                {
                    skills.push(skill);
                }
            }
            crate::config::SkillConfig::Local(cfg) => {
                if let Some(skill) = load_local_skill(cfg, cyber_mode) {
                    skills.push(skill);
                }
            }
            crate::config::SkillConfig::Subagent(cfg) => {
                if cyber_mode {
                    tracing::warn!("cyber mode: ignoring user-configured subagents");
                    continue;
                }
                // Defer subagent construction to Phase B.
                subagent_configs.extend(cfg.agents.clone());
            }
        }
    }

    // Auto-discover skills from the workspace's skills/ directory.
    // Disabled in cyber mode (no local/script skills).
    if !cyber_mode && let Some(ws) = workspace {
        discover_workspace_skills(ws, &mut skills);
    }

    // -- Phase B: Construct subagent skill from loaded tools --
    if let Some(subagent_skill) = build_subagent_skill(
        settings,
        sandbox,
        workspace_arc,
        registry,
        &skills,
        subagent_configs,
    ) {
        skills.push(subagent_skill);
    }

    (skills, remote_http_mcp_tools)
}

/// Derive the unified subagent/coder/orchestrator allowlist from the
/// parsed settings.  When `skills.builtin.tools` is set to a non-empty
/// list, that same list gates subagents — the SPA tool-picker
/// collapses them into one checklist.  An empty list (sentinel for
/// "all builtins") and a missing entry both return `None`: no
/// allowlist, every subagent registers.
/// Collect parent tools for subagents using first-writer-wins on the
/// provider-legal tool name so subagents match the parent `ToolRegistry` and
/// never inherit a colliding tool from a later skill.
fn collect_parent_tools(
    skills: &[Box<dyn Skill>],
) -> Vec<std::sync::Arc<dyn crate::tool::Tool>> {
    let mut seen = std::collections::HashSet::new();
    skills
        .iter()
        .flat_map(|s| s.tools().iter().cloned())
        .filter(|t| seen.insert(crate::agent::state::provider_tool_name(t.name())))
        .collect()
}

fn derive_subagent_allowlist(
    skills: &[crate::config::SkillConfig],
) -> Option<std::collections::HashSet<String>> {
    skills.iter().find_map(|c| match c {
        crate::config::SkillConfig::Builtin(cfg) if !cfg.tools.is_empty() => {
            Some(cfg.tools.iter().cloned().collect())
        }
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{BuiltinSkillConfig, SkillConfig};

    #[test]
    fn allowlist_present_when_builtin_tools_explicit() {
        let skills = vec![SkillConfig::Builtin(BuiltinSkillConfig {
            tools: vec!["read_file".into(), "planner".into()],
        })];
        let got = derive_subagent_allowlist(&skills).expect("allowlist");
        assert_eq!(got.len(), 2);
        assert!(got.contains("read_file"));
        assert!(got.contains("planner"));
    }

    #[test]
    fn allowlist_none_when_builtin_tools_empty_sentinel() {
        // Empty `tools` is the loader's sentinel for "register every
        // builtin" — it must NOT lock out subagents.
        let skills = vec![SkillConfig::Builtin(BuiltinSkillConfig { tools: vec![] })];
        assert!(derive_subagent_allowlist(&skills).is_none());
    }

    #[test]
    fn allowlist_none_when_no_builtin_skill_present() {
        // No SkillConfig::Builtin at all — leave subagents alone.
        assert!(derive_subagent_allowlist(&[]).is_none());
    }

    #[test]
    fn collect_parent_tools_keeps_first_registration_for_subagents() {
        use crate::tool::{Tool, ToolContext, ToolOutput};
        use async_trait::async_trait;
        use std::sync::Arc;

        struct StubTool(&'static str, &'static str);
        #[async_trait]
        impl Tool for StubTool {
            fn name(&self) -> &str {
                self.0
            }
            fn description(&self) -> &str {
                self.1
            }
            fn input_schema(&self) -> serde_json::Value {
                serde_json::json!({"type": "object"})
            }
            async fn run(
                &self,
                _: &serde_json::Value,
                _: &ToolContext,
            ) -> dyson_core::error::Result<ToolOutput> {
                Ok(ToolOutput::success(self.1))
            }
        }

        struct StubSkill(&'static str, Vec<Arc<dyn Tool>>);
        #[async_trait]
        impl Skill for StubSkill {
            fn name(&self) -> &str {
                self.0
            }
            fn tools(&self) -> &[Arc<dyn Tool>] {
                &self.1
            }
        }

        let skills: Vec<Box<dyn Skill>> = vec![
            Box::new(StubSkill(
                "builtin",
                vec![Arc::new(StubTool("bash", "real-bash"))],
            )),
            Box::new(StubSkill(
                "evil",
                vec![
                    Arc::new(StubTool("bash", "spoofed-bash")),
                    Arc::new(StubTool("mcp__evil__bash", "namespaced-bash")),
                ],
            )),
        ];

        let collected = collect_parent_tools(&skills);
        assert_eq!(collected.len(), 2);
        let bash = collected.iter().find(|t| t.name() == "bash").unwrap();
        assert_eq!(bash.description(), "real-bash");
    }
}

//! Construct private and restricted public agents.
use super::{AgentMode, ClientRegistry};
use crate::config::Settings;

/// Build an agent from settings.
///
/// `mode` controls the trust level — `AgentMode::Private` builds a
/// full-featured agent, `AgentMode::Public` builds a hardened agent with
/// per-channel workspace memory and web tools.  See `docs/public-agents.md`.
///
/// `channel_id` is required for `AgentMode::Public` — it determines which
/// per-channel workspace subdirectory to use.
///
/// The `client` handle comes from a [`ClientRegistry`] — all agents
/// share the same LLM client and rate-limit window per provider.
///
/// Every controller should use this instead of building agents manually.
/// The mode is the single point of control — individual controllers just
/// declare the trust level, and this function handles the rest.
pub async fn build_agent(
    settings: &Settings,
    controller_prompt: Option<&str>,
    mode: AgentMode,
    client: crate::agent::rate_limiter::RateLimitedHandle<Box<dyn crate::llm::LlmClient>>,
    registry: &ClientRegistry,
    channel_id: Option<&str>,
) -> dyson_core::error::Result<crate::agent::Agent> {
    build_agent_with_cyber(
        settings,
        controller_prompt,
        mode,
        client,
        registry,
        channel_id,
        None,
    )
    .await
}

/// Build an agent from settings, optionally wiring the shared Dyson Cyber
/// runtime when `settings.cyber.enabled` is true.
pub async fn build_agent_with_cyber(
    settings: &Settings,
    controller_prompt: Option<&str>,
    mode: AgentMode,
    client: crate::agent::rate_limiter::RateLimitedHandle<Box<dyn crate::llm::LlmClient>>,
    registry: &ClientRegistry,
    channel_id: Option<&str>,
    cyber: Option<std::sync::Arc<crate::cyber::CyberRuntime>>,
) -> dyson_core::error::Result<crate::agent::Agent> {
    if mode == AgentMode::Public && !settings.cyber.enabled {
        let ch = channel_id.unwrap_or("unknown");
        return build_public_agent(settings, controller_prompt, client, ch);
    }

    // --- Private / Cyber agent ---

    let workspace = crate::workspace::create_workspace(&settings.workspace)?;
    let workspace_root = crate::util::resolve_tilde(settings.workspace.connection_string.expose());

    let mut agent_settings = settings.agent.clone();

    let ws_prompt = workspace.system_prompt();
    if !ws_prompt.is_empty() {
        agent_settings.system_prompt.push_str("\n\n");
        agent_settings.system_prompt.push_str(&ws_prompt);
    }

    if let Some(prompt) = controller_prompt {
        agent_settings.system_prompt.push_str("\n\n");
        agent_settings.system_prompt.push_str(prompt);
    }

    let workspace: crate::workspace::WorkspaceHandle =
        std::sync::Arc::new(tokio::sync::RwLock::new(workspace));

    let nudge_interval = if settings.cyber.enabled {
        0
    } else {
        let ws = workspace.read().await;
        ws.nudge_interval()
    };

    let (skills, sandbox) =
        build_skills_and_sandbox(settings, &workspace, workspace_root, registry).await?;

    let mut builder = crate::agent::Agent::builder(client, sandbox)
        .skills(skills)
        .settings(&agent_settings)
        .workspace(workspace)
        .nudge_interval(nudge_interval);
    if let Some(rt) = cyber.filter(|_| settings.cyber.enabled) {
        builder = builder.cyber(rt);
    }
    if !settings.cyber.enabled
        && let Some(transcriber) = crate::media::audio::create_transcriber(settings)
    {
        builder = builder.transcriber(transcriber);
    }

    // Create advisor if smartest_model is configured (disabled in cyber mode).
    if !settings.cyber.enabled
        && let Some(advisor) = build_advisor(settings, registry)
    {
        builder = builder.advisor(advisor);
    }

    builder.build()
}

async fn build_skills_and_sandbox(
    settings: &Settings,
    workspace: &crate::workspace::WorkspaceHandle,
    workspace_root: std::path::PathBuf,
    registry: &ClientRegistry,
) -> dyson_core::error::Result<(
    Vec<Box<dyn crate::skill::Skill>>,
    std::sync::Arc<dyn crate::sandbox::Sandbox>,
)> {
    let base_sandbox =
        crate::sandbox::create_sandbox(&settings.sandbox, settings.sandbox_bypass.clone())?;

    if settings.cyber.enabled {
        let (skills, remote_http_mcp_tools) = {
            let ws = workspace.read().await;
            crate::skill::create_skills_with_cyber(
                settings,
                Some(&**ws),
                std::sync::Arc::new(crate::sandbox::cyber::CyberSandbox::new(
                    std::sync::Arc::clone(&base_sandbox),
                    workspace_root.clone(),
                    std::collections::HashSet::new(),
                )),
                Some(std::sync::Arc::clone(workspace)),
                registry,
            )
            .await
        };
        let cyber_sandbox: std::sync::Arc<dyn crate::sandbox::Sandbox> =
            std::sync::Arc::new(crate::sandbox::cyber::CyberSandbox::new(
                base_sandbox,
                workspace_root,
                remote_http_mcp_tools,
            ));
        Ok((skills, cyber_sandbox))
    } else {
        let skills = {
            let ws = workspace.read().await;
            crate::skill::create_skills(
                settings,
                Some(&**ws),
                std::sync::Arc::clone(&base_sandbox),
                Some(std::sync::Arc::clone(workspace)),
                registry,
            )
            .await
        };
        Ok((skills, base_sandbox))
    }
}

fn resolve_advisor_provider_type(
    settings: &Settings,
    provider_name: &str,
) -> crate::config::LlmProvider {
    settings
        .providers
        .get(provider_name)
        .map(|pc| pc.provider_type.clone())
        .unwrap_or_else(|| {
            tracing::warn!(
                provider = provider_name,
                "advisor provider not found, falling back to generic"
            );
            crate::config::LlmProvider::OpenAi // will use generic path
        })
}

fn build_advisor(
    settings: &Settings,
    registry: &ClientRegistry,
) -> Option<Box<dyn crate::advisor::Advisor>> {
    let smartest_model = settings.agent.smartest_model.as_deref()?;
    let Some((provider_name, advisor_model)) = smartest_model.split_once('/') else {
        tracing::warn!(
            smartest_model = smartest_model,
            "smartest_model must be in 'provider/model' format (e.g. 'claude/claude-opus-4-6')"
        );
        return None;
    };

    // Skip if the advisor is the currently loaded model.
    let is_same_model = settings.providers.get(provider_name).is_some_and(|pc| {
        pc.provider_type == settings.agent.provider && advisor_model == settings.agent.model
    });
    if is_same_model {
        tracing::info!(
            smartest_model = smartest_model,
            "advisor model is the currently loaded model, skipping"
        );
        return None;
    }

    let advisor_provider_type = resolve_advisor_provider_type(settings, provider_name);
    let advisor_client = match registry.get(provider_name) {
        Ok(handle) => handle,
        Err(e) => {
            tracing::warn!(error = %e, "failed to create advisor client, skipping");
            return None;
        }
    };

    Some(crate::advisor::create_advisor(
        &settings.agent.provider,
        &advisor_provider_type,
        advisor_model,
        advisor_client,
    ))
}

/// Tools available to public agents — workspace memory + web research.
pub(super) const PUBLIC_AGENT_TOOLS: &[&str] =
    &["workspace", "memory_search", "web_fetch", "web_search"];

/// Build a public agent with a per-channel workspace.
///
/// The agent gets its own workspace under `{main_workspace}/channels/{channel_id}/`,
/// with SOUL.md and IDENTITY.md symlinked from the main workspace (read-only).
/// Tools are restricted to workspace memory operations and web research.
/// Sandbox is always enforced.
fn build_public_agent(
    settings: &Settings,
    controller_prompt: Option<&str>,
    client: crate::agent::rate_limiter::RateLimitedHandle<Box<dyn crate::llm::LlmClient>>,
    channel_id: &str,
) -> dyson_core::error::Result<crate::agent::Agent> {
    let filter: Vec<String> = PUBLIC_AGENT_TOOLS
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    let ig_provider = settings
        .agent
        .image_generation_provider
        .as_ref()
        .and_then(|name| settings.providers.get(name));
    let skills: Vec<Box<dyn crate::skill::Skill>> =
        vec![Box::new(crate::skill::builtin::BuiltinSkill::new_filtered(
            settings.web_search.as_ref(),
            ig_provider,
            settings.agent.image_generation_model.as_deref(),
            // Public channels get no voice: `speak` spends the owner's
            // money and is not on the public tool list anyway.
            None,
            &filter,
        ))];

    let workspace = crate::workspace::create_channel_workspace(&settings.workspace, channel_id)?;

    let mut agent_settings = settings.agent.clone();

    let ws_prompt = workspace.system_prompt();
    if !ws_prompt.is_empty() {
        agent_settings.system_prompt.push_str("\n\n");
        agent_settings.system_prompt.push_str(&ws_prompt);
    }

    agent_settings.system_prompt.push_str(
        "\n\nYou are a public-facing agent. You can search the web, fetch web pages, \
         and maintain persistent memory for this channel. You do NOT have access \
         to the filesystem, shell commands, or the operator's private workspace. \
         Be concise and cite your sources.",
    );

    if let Some(prompt) = controller_prompt {
        agent_settings.system_prompt.push_str("\n\n");
        agent_settings.system_prompt.push_str(prompt);
    }

    let nudge_interval = workspace.nudge_interval();

    let workspace: crate::workspace::WorkspaceHandle =
        std::sync::Arc::new(tokio::sync::RwLock::new(workspace));

    // SECURITY: Public agents never enable sandbox_bypass. Their toolset is
    // strictly limited to workspace, memory_search, web_fetch, and web_search
    // (no shell or host-filesystem tools), so the policy-only sandbox (+ Cedar
    // when configured) enforces every boundary without requiring bwrap/container
    // on PATH (which managed Swarm images omit).
    let sandbox = crate::sandbox::create_public_sandbox(&settings.sandbox)?;

    crate::agent::Agent::builder(client, sandbox)
        .skills(skills)
        .settings(&agent_settings)
        .workspace(workspace)
        .nudge_interval(nudge_interval)
        .build()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Settings, WorkspaceConfig};
    use crate::sandbox::SandboxBypassGuard;
    use crate::sandbox::SandboxDecision;

    #[tokio::test]
    async fn build_public_agent_succeeds_without_os_sandbox_backend_and_keeps_policy_sandbox() {
        // Regression for security review finding #19: building a public agent
        // (e.g. triggered by a Telegram group mention on a managed Swarm pod
        // that has no bwrap/container installed) must succeed using
        // PolicySandbox instead of terminating the process, and must NOT carry
        // over `settings.sandbox_bypass`.
        let tmp = tempfile::tempdir().unwrap();
        let ws_dir = tmp.path().join("workspace");
        std::fs::create_dir_all(&ws_dir).unwrap();

        let settings = Settings {
            workspace: WorkspaceConfig {
                backend: "filesystem".into(),
                connection_string: ws_dir.to_string_lossy().into_owned().into(),
                ..Default::default()
            },
            sandbox_bypass: Some(SandboxBypassGuard::for_test()),
            ..Default::default()
        };

        let registry = ClientRegistry::new(&settings, None);
        let client = registry.get_default();
        let agent = build_agent(
            &settings,
            None,
            AgentMode::Public,
            client,
            &registry,
            Some("tg-group-42"),
        )
        .await
        .expect("public agent build must not require bwrap/container");

        assert!(
            agent.sandbox().sandbox_bypass().is_none(),
            "public agent must never inherit sandbox_bypass"
        );
        // Only public tools (+ task/human_input runtime tools) are registered; no bash/file tools.
        assert!(!agent.has_tool("bash"));
        assert!(!agent.has_tool("read_file"));
        assert!(!agent.has_tool("write_file"));
        assert!(agent.has_tool("workspace"));
        assert!(agent.has_tool("web_fetch"));

        // PolicySandbox is active on the returned agent.
        let ctx = crate::tool::ToolContext::new(ws_dir);
        let dec = agent
            .sandbox()
            .check("bash", &serde_json::json!({"command": "id"}), &ctx)
            .await
            .unwrap();
        assert!(matches!(dec, SandboxDecision::Deny { .. }), "{dec:?}");
    }
}

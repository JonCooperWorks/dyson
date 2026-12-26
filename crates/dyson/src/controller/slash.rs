use std::collections::HashSet;
use std::sync::Arc;

use async_trait::async_trait;
use serde::Serialize;
use tokio::sync::RwLock;

use crate::agent::rate_limiter::RateLimitedHandle;
use crate::config::Settings;
use crate::llm::{CompletionConfig, LlmClient, StreamResponse, ToolDefinition};
use crate::skill::local::{LocalSkill, RESERVED_SLASH_COMMANDS};
use crate::tool::ToolOutput;
use dyson_core::message::{ContentBlock, Message};

use super::Output;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct SlashCommandInfo {
    pub cmd: String,
    pub desc: String,
    pub src: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutableSlashCommand {
    pub command: String,
    pub tool_name: String,
    pub raw: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlashDispatch {
    NotSlash,
    BuiltinOrUnhandled,
    Handled(String),
}

struct DirectSlashLlm;

#[async_trait]
impl LlmClient for DirectSlashLlm {
    async fn stream(
        &self,
        _messages: &[Message],
        _system: &str,
        _system_suffix: &str,
        _tools: &[ToolDefinition],
        _tool_instances: &std::collections::HashMap<String, std::sync::Arc<dyn crate::tool::Tool>>,
        _config: &CompletionConfig,
    ) -> dyson_core::error::Result<StreamResponse> {
        Err(dyson_core::error::DysonError::Config(
            "direct slash command attempted to call the LLM".to_string(),
        ))
    }
}

pub fn builtin_commands() -> Vec<SlashCommandInfo> {
    vec![
        command("/clear", "Clear this conversation", "controller"),
        command(
            "/compact",
            "Summarise transcript in-place to free context",
            "controller",
        ),
        command("/model", "Switch model for this conversation", "controller"),
        command("/models", "List available models", "controller"),
        command("/logs", "Show recent controller logs", "controller"),
        command("/loop", "Schedule a recurring prompt", "controller"),
        command("/stop", "Cancel the current turn", "controller"),
        command("/agents", "List running background agents", "controller"),
        command("/fork-from", "Fork a new conversation from a point", "web"),
    ]
}

pub fn commands_for_settings(settings: &Settings) -> Vec<SlashCommandInfo> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    for cmd in builtin_commands() {
        seen.insert(cmd.cmd.clone());
        out.push(cmd);
    }
    for cmd in local_skill_commands(settings) {
        if seen.insert(cmd.cmd.clone()) {
            out.push(cmd);
        }
    }
    out.sort_by(|a, b| a.cmd.cmp(&b.cmd));
    out
}

pub fn find_executable(settings: &Settings, prompt: &str) -> Option<ExecutableSlashCommand> {
    let (command, raw) = parse_command(prompt)?;
    local_skill_commands(settings)
        .into_iter()
        .find(|candidate| candidate.cmd == command)
        .and_then(|candidate| {
            candidate.tool.map(|tool_name| ExecutableSlashCommand {
                command: command.to_string(),
                tool_name,
                raw: raw.to_string(),
            })
        })
}

pub fn known_command(settings: &Settings, command: &str) -> bool {
    RESERVED_SLASH_COMMANDS.contains(&command)
        || local_skill_commands(settings)
            .iter()
            .any(|candidate| candidate.cmd == command)
}

pub fn suggestions(settings: &Settings, command: &str) -> Vec<String> {
    commands_for_settings(settings)
        .into_iter()
        .filter(|candidate| {
            candidate.cmd.starts_with(command)
                || command.starts_with(&candidate.cmd)
                || candidate.cmd.contains(command.trim_start_matches('/'))
        })
        .take(5)
        .map(|candidate| candidate.cmd)
        .collect()
}

pub fn parse_command(prompt: &str) -> Option<(&str, &str)> {
    let trimmed = prompt.trim_start();
    if !trimmed.starts_with('/') {
        return None;
    }
    let mut parts = trimmed.splitn(2, char::is_whitespace);
    let command = parts.next()?;
    let raw = parts.next().unwrap_or("").trim_start();
    Some((command, raw))
}

pub fn should_handle_without_llm(settings: &Settings, prompt: &str) -> bool {
    let Some((command, _)) = parse_command(prompt) else {
        return false;
    };
    find_executable(settings, prompt).is_some() || !known_command(settings, command)
}

pub async fn dispatch_without_llm(
    output: &mut dyn Output,
    settings: &Settings,
    prompt: &str,
    attachments_present: bool,
    initial_messages: Vec<Message>,
) -> dyson_core::error::Result<Option<Vec<Message>>> {
    let Some((command, _)) = parse_command(prompt) else {
        return Ok(None);
    };

    if let Some(exec) = find_executable(settings, prompt) {
        let response = if attachments_present {
            format!(
                "{} does not accept file attachments yet. Send the command with text only.",
                exec.command
            )
        } else {
            let mut agent = match build_direct_agent_for_skill(settings, command)? {
                Some(agent) => agent,
                None => {
                    let response = unknown_command_response(settings, command);
                    output.text_delta(&response)?;
                    let messages = append_direct_messages(initial_messages, prompt, &response);
                    return Ok(Some(messages));
                }
            };
            agent.set_messages(initial_messages);
            let tool_output = agent
                .execute_tool_direct(
                    &exec.tool_name,
                    serde_json::json!({
                        "raw": exec.raw,
                        "command": exec.command,
                        "args": exec.raw.split_whitespace().collect::<Vec<_>>(),
                    }),
                )
                .await?;
            emit_side_channels(output, &tool_output)?;
            let response = tool_output.content;
            output.text_delta(&response)?;
            agent.append_direct_turn(prompt, &response);
            return Ok(Some(agent.messages().to_vec()));
        };
        output.text_delta(&response)?;
        let messages = append_direct_messages(initial_messages, prompt, &response);
        return Ok(Some(messages));
    }

    if known_command(settings, command) {
        return Ok(None);
    }

    let response = unknown_command_response(settings, command);
    output.text_delta(&response)?;
    let messages = append_direct_messages(initial_messages, prompt, &response);
    Ok(Some(messages))
}

pub async fn dispatch_executable(
    agent: &mut crate::agent::Agent,
    output: &mut dyn Output,
    settings: &Settings,
    prompt: &str,
    attachments_present: bool,
) -> dyson_core::error::Result<SlashDispatch> {
    let Some((command, _)) = parse_command(prompt) else {
        return Ok(SlashDispatch::NotSlash);
    };

    if let Some(exec) = find_executable(settings, prompt) {
        let response = if attachments_present {
            format!(
                "{} does not accept file attachments yet. Send the command with text only.",
                exec.command
            )
        } else {
            let tool_output = agent
                .execute_tool_direct(
                    &exec.tool_name,
                    serde_json::json!({
                        "raw": exec.raw,
                        "command": exec.command,
                        "args": exec.raw.split_whitespace().collect::<Vec<_>>(),
                    }),
                )
                .await?;
            emit_side_channels(output, &tool_output)?;
            tool_output.content
        };
        output.text_delta(&response)?;
        agent.append_direct_turn(prompt, &response);
        return Ok(SlashDispatch::Handled(response));
    }

    if known_command(settings, command) {
        return Ok(SlashDispatch::BuiltinOrUnhandled);
    }

    let suggestions = suggestions(settings, command);
    let response = unknown_command_response_from_suggestions(command, suggestions);
    output.text_delta(&response)?;
    agent.append_direct_turn(prompt, &response);
    Ok(SlashDispatch::Handled(response))
}

fn emit_side_channels(
    output: &mut dyn Output,
    tool_output: &ToolOutput,
) -> dyson_core::error::Result<()> {
    for file_path in &tool_output.files {
        output.send_file(file_path)?;
    }
    for checkpoint in &tool_output.checkpoints {
        output.checkpoint(checkpoint)?;
    }
    for artefact in &tool_output.artefacts {
        output.send_artefact(artefact)?;
    }
    Ok(())
}

fn build_direct_agent_for_skill(
    settings: &Settings,
    command: &str,
) -> dyson_core::error::Result<Option<crate::agent::Agent>> {
    let workspace = crate::workspace::create_workspace(&settings.workspace)?;
    let mut selected: Option<LocalSkill> = None;
    for dir in workspace.skill_dirs() {
        match LocalSkill::from_dir(&dir) {
            Ok(skill)
                if skill.slash_command() == Some(command)
                    && skill.executable_tool_name().is_some() =>
            {
                selected = Some(skill);
                break;
            }
            Ok(_) => {}
            Err(e) => {
                tracing::warn!(path = %dir.display(), error = %e, "failed to inspect local skill slash command");
            }
        }
    }

    let Some(skill) = selected else {
        return Ok(None);
    };

    let workspace: crate::workspace::WorkspaceHandle = Arc::new(RwLock::new(workspace));
    let sandbox =
        crate::sandbox::create_sandbox(&settings.sandbox, settings.sandbox_bypass.clone())?;
    let client = RateLimitedHandle::unlimited(Box::new(DirectSlashLlm) as Box<dyn LlmClient>);
    let agent = crate::agent::Agent::builder(client, sandbox)
        .skills(vec![Box::new(skill)])
        .settings(&settings.agent)
        .workspace(workspace)
        .build()?;
    Ok(Some(agent))
}

fn append_direct_messages(
    mut messages: Vec<Message>,
    user_input: &str,
    assistant_output: &str,
) -> Vec<Message> {
    messages.push(Message::user(user_input));
    messages.push(Message::assistant(vec![ContentBlock::Text {
        text: assistant_output.to_string(),
    }]));
    messages
}

fn unknown_command_response(settings: &Settings, command: &str) -> String {
    unknown_command_response_from_suggestions(command, suggestions(settings, command))
}

fn unknown_command_response_from_suggestions(command: &str, suggestions: Vec<String>) -> String {
    if suggestions.is_empty() {
        format!(
            "Unknown slash command '{command}'. Open the command palette to see available commands."
        )
    } else {
        format!(
            "Unknown slash command '{command}'. Did you mean {}?",
            suggestions.join(", ")
        )
    }
}

fn local_skill_commands(settings: &Settings) -> Vec<SlashCommandInfo> {
    if settings.cyber.enabled {
        return Vec::new();
    }
    let Ok(workspace) = crate::workspace::create_workspace(&settings.workspace) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for dir in workspace.skill_dirs() {
        match LocalSkill::from_dir(&dir) {
            Ok(skill) => {
                let Some(cmd) = skill.slash_command() else {
                    continue;
                };
                out.push(SlashCommandInfo {
                    cmd: cmd.to_string(),
                    desc: skill.skill_description().to_string(),
                    src: "skill".to_string(),
                    tool: skill.executable_tool_name(),
                });
            }
            Err(e) => {
                tracing::warn!(path = %dir.display(), error = %e, "failed to inspect local skill slash command");
            }
        }
    }
    out
}

fn command(cmd: &str, desc: &str, src: &str) -> SlashCommandInfo {
    SlashCommandInfo {
        cmd: cmd.to_string(),
        desc: desc.to_string(),
        src: src.to_string(),
        tool: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::Credential;

    #[test]
    fn parse_command_splits_raw_tail() {
        assert_eq!(
            parse_command("/skill hello world"),
            Some(("/skill", "hello world"))
        );
        assert_eq!(parse_command("  /skill"), Some(("/skill", "")));
        assert_eq!(parse_command("not /skill"), None);
    }

    #[test]
    fn initial_slash_fast_path_only_handles_executable_or_unknown() {
        let mut settings = Settings::default();
        settings.workspace.connection_string = Credential::new(
            tempfile::tempdir()
                .unwrap()
                .path()
                .to_string_lossy()
                .to_string(),
        );

        assert!(!should_handle_without_llm(&settings, "/clear"));
        assert!(should_handle_without_llm(&settings, "/not-a-command"));
        assert!(!should_handle_without_llm(&settings, "plain chat"));
    }

    #[tokio::test]
    async fn dispatch_without_llm_executes_local_skill_with_no_provider() {
        let tmp = tempfile::tempdir().unwrap();
        let skill_dir = tmp.path().join("skills/skill-echo");
        std::fs::create_dir_all(skill_dir.join("bin")).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "Echoes input\n\nInstructions.\n",
        )
        .unwrap();
        std::fs::write(skill_dir.join("bin/run.sh"), "cat\n").unwrap();
        std::fs::write(
            skill_dir.join("dyson-skill.json"),
            r#"{
              "schema_version": 2,
              "name": "skill-echo",
              "description": "Echoes input",
              "slash_command": "/skill-echo",
              "execution": { "kind": "script", "entrypoint": "bin/run.sh", "timeout_ms": 5000 }
            }"#,
        )
        .unwrap();

        let mut settings = Settings {
            sandbox_bypass: Some(crate::sandbox::SandboxBypassGuard::for_test()),
            ..Default::default()
        };
        settings.agent.model = crate::controller::WARMUP_PLACEHOLDER.into();
        settings.workspace.connection_string =
            Credential::new(tmp.path().to_string_lossy().to_string());
        let mut output = crate::controller::recording::RecordingOutput::new();

        let messages = dispatch_without_llm(
            &mut output,
            &settings,
            "/skill-echo hello",
            false,
            Vec::new(),
        )
        .await
        .unwrap()
        .expect("slash handled");

        assert!(output.text().contains("\"raw\":\"hello\""));
        assert_eq!(messages.len(), 2);
        assert!(matches!(
            messages[0].content.first(),
            Some(ContentBlock::Text { text }) if text == "/skill-echo hello"
        ));
    }
}

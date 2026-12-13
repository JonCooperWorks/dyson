//! Cyber-mode dispatch sandbox: enforces the cyber tool allowlist and
//! workspace read-path confinement at tool dispatch time, independently of
//! registration-time filtering and even when the underlying sandbox is
//! `DangerousNoSandbox` inside a Swarm microVM.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;

use crate::cyber::{CYBER_BUILTIN_TOOLS, is_cyber_tool_allowed, validate_cyber_read_path};
use crate::sandbox::{Sandbox, SandboxBypassGuard, SandboxDecision};
use crate::tool::{ToolContext, ToolOutput, resolve_and_validate_path};
use dyson_core::error::Result;

pub struct CyberSandbox {
    inner: Arc<dyn Sandbox>,
    workspace: PathBuf,
    remote_http_mcp_tools: HashSet<String>,
}

impl CyberSandbox {
    pub fn new(
        inner: Arc<dyn Sandbox>,
        workspace: PathBuf,
        remote_http_mcp_tools: HashSet<String>,
    ) -> Self {
        Self {
            inner,
            workspace,
            remote_http_mcp_tools,
        }
    }
}

fn check_input_paths(
    workspace: &Path,
    working_dir: &Path,
    input: &serde_json::Value,
) -> std::result::Result<(), String> {
    let mut paths = Vec::new();
    for key in ["file_path", "path"] {
        if let Some(p) = input.get(key).and_then(serde_json::Value::as_str) {
            paths.push(p);
        }
    }
    for nested in ["source", "sink"] {
        if let Some(p) = input
            .get(nested)
            .and_then(|v| v.get("file"))
            .and_then(serde_json::Value::as_str)
        {
            paths.push(p);
        }
    }
    for p in paths {
        let resolved = resolve_and_validate_path(working_dir, p, None)?;
        validate_cyber_read_path(workspace, &resolved)?;
    }
    Ok(())
}

#[async_trait]
impl Sandbox for CyberSandbox {
    async fn check(
        &self,
        tool_name: &str,
        input: &serde_json::Value,
        ctx: &ToolContext,
    ) -> Result<SandboxDecision> {
        if !is_cyber_tool_allowed(tool_name, &self.remote_http_mcp_tools) {
            return Ok(SandboxDecision::Deny {
                reason: format!("tool '{tool_name}' is not permitted in cyber mode"),
            });
        }

        if tool_name != "exploit_builder"
            && CYBER_BUILTIN_TOOLS.contains(&tool_name)
            && let Err(reason) = check_input_paths(&self.workspace, &ctx.working_dir, input)
        {
            return Ok(SandboxDecision::Deny { reason });
        }

        match self.inner.check(tool_name, input, ctx).await? {
            SandboxDecision::Redirect {
                tool_name: target, ..
            } if !is_cyber_tool_allowed(&target, &self.remote_http_mcp_tools) => {
                Ok(SandboxDecision::Deny {
                    reason: format!(
                        "sandbox redirect target '{target}' is not permitted in cyber mode"
                    ),
                })
            }
            other => Ok(other),
        }
    }

    fn sandbox_bypass(&self) -> Option<&SandboxBypassGuard> {
        // Never allow working-directory path bypass in cyber mode.
        None
    }

    fn cyber_workspace(&self) -> Option<&Path> {
        Some(&self.workspace)
    }

    fn cyber_remote_mcp_tools(&self) -> Option<&HashSet<String>> {
        Some(&self.remote_http_mcp_tools)
    }

    async fn check_skill_script(
        &self,
        _command: &str,
        _skill_dir: &Path,
        _ctx: &ToolContext,
    ) -> Result<SandboxDecision> {
        Ok(SandboxDecision::Deny {
            reason: "local skill scripts are disabled in cyber mode".into(),
        })
    }

    async fn after(
        &self,
        tool_name: &str,
        input: &serde_json::Value,
        output: &mut ToolOutput,
    ) -> Result<()> {
        self.inner.after(tool_name, input, output).await
    }
}

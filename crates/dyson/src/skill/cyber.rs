//! CyberSkill — exposes Glitch's 7 testing harnesses, 3 read-only run tools,
//! and 17 parent-agent Board tools to Dyson's agent loop.
//!
//! Security invariants enforced here:
//! - Every harness schema enforces `"additionalProperties": false`, AND `run()`
//!   filters arguments through `dyson_cyber::agent_tools::filter_agent_arguments`
//!   before calling `harness.prepare_agent_request`, so the model can never set
//!   privileged fields (`engagement`, `auth_file`, `all_methods`, `resume_from`,
//!   `investigation`, `ledger_read`).
//! - Live-target tools yield a durable `HumanInputRequest` carrying a
//!   `CyberApprovalGate` and NEVER launch until the operator supplies a valid
//!   engagement boundary through Dyson's human-input approval flow.
//! - Subagents (`ctx.depth > 0`) cannot approve or launch live targets.
//! - Every tool result from harnesses and run inspection tools is wrapped in
//!   `<tool-output untrusted="true">` (with any embedded closing tags escaped).
//!   Board tool outputs are already marked untrusted by `dyson-cyber-ledger`.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use dyson_common::cyber_ledger::{self, Audience};
use dyson_core::error::Result;
use dyson_cyber::agent_tools::{
    SYSTEM_PROMPT_RULES, engagement_boundary_schema, filter_agent_arguments, list_runs,
    list_runs_schema, read_run_output, read_run_output_schema, read_run_report,
    read_run_report_schema, run_result, untrusted,
};
use dyson_cyber::runs::{Owner, RunError};
use dyson_cyber::tools::{Approval, Harness, Hold, all as all_harnesses};
use dyson_harness::continuation::{CyberApprovalGate, HumanInputRequest};
use serde_json::{Value, json};

use crate::skill::Skill;
use crate::tool::{Tool, ToolContext, ToolExecutionPlan, ToolOutput};

/// Live cyber scans can run up to 120 minutes; give the tool barrier 130 min.
const HARNESS_TIMEOUT_MS: u64 = 130 * 60 * 1000;

/// Enforce `"additionalProperties": false` on every agent harness schema so
/// Dyson's schema validator rejects undeclared/privileged fields up front.
fn strict_object_schema(mut schema: Value) -> Value {
    if let Some(obj) = schema.as_object_mut() {
        obj.entry("additionalProperties".to_owned())
            .or_insert(Value::Bool(false));
    }
    schema
}

struct CyberHarnessTool {
    harness: Arc<dyn Harness>,
    tool_name: &'static str,
    description: &'static str,
    schema: Value,
}

impl CyberHarnessTool {
    fn from_harness(harness: Box<dyn Harness>) -> Option<Self> {
        let spec = harness.agent_tool()?;
        let harness: Arc<dyn Harness> = Arc::from(harness);
        Some(Self {
            harness,
            tool_name: spec.name,
            description: spec.description,
            schema: strict_object_schema(spec.parameters),
        })
    }
}

#[async_trait]
impl Tool for CyberHarnessTool {
    fn name(&self) -> &str {
        self.tool_name
    }

    fn description(&self) -> &str {
        self.description
    }

    fn input_schema(&self) -> Value {
        self.schema.clone()
    }

    fn agent_only(&self) -> bool {
        true
    }

    fn execution_plan(&self, _input: &Value, _ctx: &ToolContext) -> ToolExecutionPlan {
        // Barrier semantics (like HumanInputTool): a live-target harness may
        // durably pause for operator engagement-boundary approval, so later
        // tool calls in the same batch must not execute concurrently ahead of
        // that gate.
        ToolExecutionPlan {
            timeout_ms: HARNESS_TIMEOUT_MS,
            ..ToolExecutionPlan::read("global:tool-execution")
        }
    }

    async fn run(&self, input: &Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let Some(cyber) = &ctx.cyber else {
            return Ok(ToolOutput::error(
                "Cyber runtime is not attached to this conversation.",
            ));
        };

        // Defense in depth: strip anything not declared in the harness's agent
        // schema (so privileged fields can never pass even if schema validation
        // was bypassed).
        let filtered = match filter_agent_arguments(&self.schema, input) {
            Ok(v) => v,
            Err(msg) => return Ok(ToolOutput::error(msg)),
        };

        let chat_id = ctx.current_chat_id.as_deref().unwrap_or("");
        let grants = cyber
            .runtime
            .boundaries_for_chat(chat_id, cyber.history.as_deref());

        let harness = Arc::clone(&self.harness);
        let prepared =
            tokio::task::spawn_blocking(move || harness.prepare_agent_request(filtered, &grants))
                .await
                .map_err(|e| dyson_core::error::DysonError::tool(self.tool_name, e.to_string()))?;

        let mut request = match prepared {
            Ok(req) => req,
            Err(Hold::Refused(msg)) => return Ok(ToolOutput::error(msg)),
            Err(Hold::Approval(Approval::EngagementBoundary { host, target })) => {
                if ctx.depth > 0 {
                    return Ok(ToolOutput::error(
                        "Return this live-target scan request to the parent agent for operator approval.",
                    ));
                }
                let Some(tool_use_id) = ctx.tool_use_id.clone() else {
                    return Ok(ToolOutput::error(
                        "Live-target authorization requires a durable run with a tool call id.",
                    ));
                };
                let schema = engagement_boundary_schema(&host, &target);
                let question = format!(
                    "Authorize live testing against '{host}' ({target}) with {}?\n\
                     Provide the engagement boundary fields below to approve, or decline to cancel.",
                    self.harness.label()
                );
                let mut out = ToolOutput::success("");
                out.human_input = Some(HumanInputRequest {
                    id: tool_use_id,
                    question,
                    schema,
                    cyber_approval: Some(CyberApprovalGate {
                        harness: self.harness.id().to_owned(),
                        host,
                        target,
                    }),
                });
                return Ok(out);
            }
        };

        // Stamp harness id so `Runs::start_as` routes to this exact harness.
        if let Some(obj) = request.as_object_mut() {
            obj.insert("harness".to_owned(), json!(self.harness.id()));
        }

        // Only file in an investigation when BOTH a verified Swarm operator
        // user_id AND a bound investigation exist and pass `check_filing`.
        let filed_investigation = match (&cyber.user_id, &cyber.investigation) {
            (Some(user), Some(inv)) => {
                match cyber.runtime.ledger.check_filing(user, inv, &[]).await {
                    Ok(()) => Some(inv.clone()),
                    Err(refusal) => {
                        tracing::debug!(
                            user,
                            investigation = inv,
                            status = refusal.status,
                            "cyber harness: skipping investigation filing"
                        );
                        None
                    }
                }
            }
            _ => None,
        };

        let runs = Arc::clone(&cyber.runtime.runs);
        let session_opt = ctx.current_chat_id.clone();
        let user_opt = cyber.user_id.clone();
        let inv_opt = filed_investigation.clone();
        let started = tokio::task::spawn_blocking(move || {
            let owner = Owner {
                session: session_opt.as_deref(),
                user_id: user_opt.as_deref(),
                investigation: inv_opt.as_deref(),
                read: &[],
                request_event: None,
            };
            runs.start_as(&request, owner)
        })
        .await
        .map_err(|e| dyson_core::error::DysonError::tool(self.tool_name, e.to_string()))?;

        let run = match started {
            Ok(run) => run,
            Err(RunError::Invalid(msg)) => return Ok(ToolOutput::error(msg)),
            Err(RunError::NotFound) => return Ok(ToolOutput::error("Harness or run not found")),
            Err(RunError::Io(e)) => {
                return Ok(ToolOutput::error(format!("Could not start run: {e}")));
            }
        };

        if run.investigation.is_some() {
            cyber.runtime.ledger.run_started(&run, &[]).await;
        }

        let run_id = run.id.clone();
        let finished = loop {
            match cyber.runtime.runs.get(&run_id) {
                Ok(current) if !current.active() => break current,
                Ok(_) => {}
                Err(_) => {
                    return Ok(ToolOutput::error(format!(
                        "Run {run_id} could not be read while waiting for completion."
                    )));
                }
            }
            tokio::select! {
                _ = ctx.cancellation.cancelled() => {
                    let _ = cyber.runtime.runs.cancel(&run_id);
                    return Ok(ToolOutput::error(format!("Run {run_id} was cancelled.")));
                }
                _ = tokio::time::sleep(Duration::from_millis(200)) => {}
            }
        };

        let runs = Arc::clone(&cyber.runtime.runs);
        let summary = tokio::task::spawn_blocking(move || run_result(&runs, &finished))
            .await
            .map_err(|e| dyson_core::error::DysonError::tool(self.tool_name, e.to_string()))?;

        Ok(ToolOutput::success(untrusted(&summary)))
    }
}

#[derive(Clone, Copy)]
enum RunToolKind {
    List,
    ReadReport,
    ReadOutput,
}

struct CyberRunTool {
    kind: RunToolKind,
}

#[async_trait]
impl Tool for CyberRunTool {
    fn name(&self) -> &str {
        match self.kind {
            RunToolKind::List => "list_runs",
            RunToolKind::ReadReport => "read_run_report",
            RunToolKind::ReadOutput => "read_run_output",
        }
    }

    fn description(&self) -> &str {
        match self.kind {
            RunToolKind::List => {
                "The latest 30 runs in this VM, newest first: id, tool, target, status, start time. Includes runs the operator started by hand."
            }
            RunToolKind::ReadReport => {
                "Without file: list a run's report files. With file: up to 24 KiB of that report from offset (bytes)."
            }
            RunToolKind::ReadOutput => {
                "The last 16 KiB of a run's console output, for a failed or odd run."
            }
        }
    }

    fn input_schema(&self) -> Value {
        match self.kind {
            RunToolKind::List => list_runs_schema(),
            RunToolKind::ReadReport => read_run_report_schema(),
            RunToolKind::ReadOutput => read_run_output_schema(),
        }
    }

    fn agent_only(&self) -> bool {
        true
    }

    async fn run(&self, input: &Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let Some(cyber) = &ctx.cyber else {
            return Ok(ToolOutput::error(
                "Cyber runtime is not attached to this conversation.",
            ));
        };
        let runs = Arc::clone(&cyber.runtime.runs);
        let args = input.clone();
        let kind = self.kind;
        let out = tokio::task::spawn_blocking(move || match kind {
            RunToolKind::List => Ok(list_runs(&runs, &args)),
            RunToolKind::ReadReport => read_run_report(&runs, &args),
            RunToolKind::ReadOutput => read_run_output(&runs, &args),
        })
        .await
        .map_err(|e| dyson_core::error::DysonError::tool(self.name(), e.to_string()))?;

        match out {
            Ok(text) => Ok(ToolOutput::success(untrusted(&text))),
            Err(msg) => Ok(ToolOutput::error(msg)),
        }
    }
}

struct CyberBoardTool {
    tool_name: String,
    description: String,
    schema: Value,
}

#[async_trait]
impl Tool for CyberBoardTool {
    fn name(&self) -> &str {
        &self.tool_name
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn input_schema(&self) -> Value {
        self.schema.clone()
    }

    fn agent_only(&self) -> bool {
        true
    }

    async fn run(&self, input: &Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let Some(cyber) = &ctx.cyber else {
            return Ok(ToolOutput::error(
                "Cyber runtime is not attached to this conversation.",
            ));
        };
        let Some(user_id) = cyber.user_id.as_deref() else {
            return Ok(ToolOutput::error(
                "Board tools require a verified Swarm operator session.",
            ));
        };
        let Some(investigation) = cyber.investigation.as_deref() else {
            return Ok(ToolOutput::error(
                "No investigation is bound to this conversation. Bind an investigation to use Board tools.",
            ));
        };
        let chat_id = ctx.current_chat_id.as_deref().unwrap_or("default");
        let Some(agent_ledger) = cyber
            .runtime
            .ledger
            .agent_tools(user_id, chat_id, investigation)
            .await
        else {
            return Ok(ToolOutput::error(
                "The investigation Board is currently unavailable.",
            ));
        };
        match agent_ledger.call_value(&self.tool_name, input).await {
            Ok(json_text) => Ok(ToolOutput::success(json_text)),
            Err(err) => Ok(ToolOutput::error(err)),
        }
    }
}

/// Skill bundling all Dyson Cyber tools (7 harnesses, 3 run tools, 17 Board
/// tools) and the cyber operational system-prompt rules.
pub struct CyberSkill {
    tools: Vec<Arc<dyn Tool>>,
}

impl CyberSkill {
    pub fn new() -> Self {
        let mut tools: Vec<Arc<dyn Tool>> = Vec::new();
        for harness in all_harnesses() {
            if let Some(tool) = CyberHarnessTool::from_harness(harness) {
                tools.push(Arc::new(tool));
            }
        }
        tools.push(Arc::new(CyberRunTool {
            kind: RunToolKind::List,
        }));
        tools.push(Arc::new(CyberRunTool {
            kind: RunToolKind::ReadReport,
        }));
        tools.push(Arc::new(CyberRunTool {
            kind: RunToolKind::ReadOutput,
        }));

        if let Some(board_tools) = cyber_ledger::schemas(Audience::Session)["tools"].as_array() {
            for spec in board_tools {
                let Some(name) = spec.get("name").and_then(Value::as_str) else {
                    continue;
                };
                if !crate::cyber::CYBER_BOARD_TOOLS.contains(&name) {
                    continue;
                }
                let description = spec
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let schema = spec
                    .get("inputSchema")
                    .cloned()
                    .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
                tools.push(Arc::new(CyberBoardTool {
                    tool_name: name.to_owned(),
                    description,
                    schema,
                }));
            }
        }

        Self { tools }
    }
}

impl Default for CyberSkill {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Skill for CyberSkill {
    fn name(&self) -> &str {
        "cyber"
    }

    fn tools(&self) -> &[Arc<dyn Tool>] {
        &self.tools
    }

    fn system_prompt(&self) -> Option<&str> {
        Some(SYSTEM_PROMPT_RULES)
    }
}

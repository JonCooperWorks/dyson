// ===========================================================================
// Tool execution engine — sandbox-gated tool dispatch with hooks and timing.
//
// Extracted from agent/mod.rs to keep the core agent loop focused on
// iteration logic.  This module handles:
//   - Rate-limit checking per call
//   - Dependency analysis for parallel/sequential execution
//   - Sandbox gating (Allow/Deny/Redirect)
//   - Pre/post tool hooks
//   - Timing and structured logging
//   - Result formatting and file dispatch
// ===========================================================================

use crate::controller::Output;
use crate::llm::ToolDefinition;
use crate::sandbox::SandboxDecision;
use crate::tool::{ToolContext, ToolExecutionPlan, ToolOutput};
use dyson_core::error::{DysonError, Result};
use dyson_core::message::Message;

use super::Agent;
use super::stream_handler::ToolCall;
use dyson_harness::scheduler::{DependencyAnalyzer, ExecutionPhase};

impl Agent {
    /// Execute one registered tool directly, without an LLM turn.
    ///
    /// Used by controller-owned slash commands for executable local skills.
    /// The call still flows through the normal sandbox, hooks, timeout/cancel
    /// context, and skill after_tool hook; the caller decides how to render
    /// and persist the user-visible response.
    pub async fn execute_tool_direct(
        &mut self,
        tool_name: &str,
        input: serde_json::Value,
    ) -> Result<ToolOutput> {
        self.ensure_startable()?;
        self.begin_run_protocol_with_mode(true)?;
        let result = if let Err(e) = self.limiter.check(tool_name) {
            Ok(ToolOutput::error(e.to_string()))
        } else {
            let call = ToolCall::new(tool_name, input);
            self.transition(super::continuation::Transition::Selected(vec![
                call.clone(),
            ]))?;
            self.execute_tool_call_durable(&call)
                .await
                .map(|(output, _)| output)
        };
        if result.as_ref().is_ok_and(|out| !out.is_error) {
            self.last_run_status = dyson_harness::protocol::RunStatus::Completed;
        }
        self.finish_run_protocol(&result);
        result
    }

    /// Screen a single tool call against prior admission, repeated-failure caps,
    /// disabled-tools mode, and rate limits.
    ///
    /// Returns `Ok(true)` if the call may execute, or `Ok(false)` if an error
    /// `tool_result` was recorded in conversation history instead.
    fn admit_tool_call(&mut self, call: &ToolCall) -> Result<bool> {
        if self.tool_admitted(&call.id) {
            return Ok(true);
        }
        if self
            .repeated_failures
            .get(&format!("{}:{}", call.name, call.input))
            .copied()
            .unwrap_or(0)
            >= 3
        {
            // Count withheld repetitions against the same user-turn cap.
            let reason = self.limiter.check(&call.name).err().map_or_else(
                || {
                    "NO PROGRESS: identical invocation repeatedly failed. Change arguments or approach; do not repeat it."
                        .into()
                },
                |e| e.to_string(),
            );
            self.conversation
                .messages
                .push(Message::tool_result(&call.id, &reason, true));
            self.transition(super::continuation::Transition::Observed(call.id.clone()))?;
            return Ok(false);
        }
        // Definitions were withheld from the model, so any call it makes
        // is unadvertised; refuse rather than run it.
        if self.tool_registry.disabled {
            tracing::warn!(tool = call.name, "tool call while tools are disabled");
            self.conversation.messages.push(Message::tool_result(
                &call.id,
                &format!(
                    "Tools are disabled for this model; '{}' was not run",
                    call.name
                ),
                true,
            ));
            self.transition(super::continuation::Transition::Observed(call.id.clone()))?;
            return Ok(false);
        }
        if let Err(e) = self.limiter.check(&call.name) {
            tracing::warn!(tool = call.name, error = %e, "tool call rate-limited");
            self.conversation
                .messages
                .push(Message::tool_result(&call.id, &e.to_string(), true));
            self.transition(super::continuation::Transition::Observed(call.id.clone()))?;
            return Ok(false);
        }
        Ok(true)
    }

    async fn execute_tool_phase(
        &mut self,
        phase: ExecutionPhase,
        allowed_calls: &[&ToolCall],
        output: &mut dyn Output,
    ) -> Result<()> {
        match phase {
            ExecutionPhase::Parallel(indices) => {
                let futs: Vec<_> = indices
                    .iter()
                    .map(|&idx| self.execute_tool_call_durable(allowed_calls[idx]))
                    .collect();
                let results = futures_util::future::join_all(futs).await;
                for (&idx, result) in indices.iter().zip(results) {
                    self.handle_tool_result(allowed_calls[idx], result, output)?;
                }
            }
            ExecutionPhase::Sequential(indices) => {
                for &idx in &indices {
                    if self.pause_at_boundary()? {
                        break;
                    }
                    let result = self.execute_tool_call_durable(allowed_calls[idx]).await;
                    self.handle_tool_result(allowed_calls[idx], result, output)?;
                }
            }
        }
        Ok(())
    }

    /// Check rate limits, analyze dependencies, and execute tool calls in phases.
    pub(super) async fn execute_tool_calls(
        &mut self,
        tool_calls: &[ToolCall],
        output: &mut dyn Output,
    ) -> Result<()> {
        if self.pause_at_boundary()? {
            return Ok(());
        }
        let mut limited_calls: Vec<usize> = Vec::with_capacity(tool_calls.len());
        let mut persisted_rate_limit_result = false;
        for (i, call) in tool_calls.iter().enumerate() {
            if self.admit_tool_call(call)? {
                limited_calls.push(i);
            } else {
                persisted_rate_limit_result = true;
            }
        }
        if persisted_rate_limit_result {
            self.persist();
        }
        self.checkpoint_run()?;

        let allowed_calls: Vec<&ToolCall> = limited_calls.iter().map(|&i| &tool_calls[i]).collect();

        if allowed_calls.is_empty() {
            return Ok(());
        }

        let plans: Vec<_> = allowed_calls
            .iter()
            .map(|call| {
                self.tool_registry
                    .get(&call.name)
                    .map_or_else(crate::tool::ToolExecutionPlan::exclusive, |tool| {
                        tool.execution_plan(&call.input, &self.tool_context)
                    })
            })
            .collect();
        let phases = DependencyAnalyzer::analyze_plans(&plans);

        for phase in phases {
            if self.pause_at_boundary()? {
                break;
            }
            self.execute_tool_phase(phase, &allowed_calls, output)
                .await?;
        }

        Ok(())
    }

    /// Make one final tool-free LLM call to summarize progress.
    pub(super) async fn summarize_on_max_iterations(
        &mut self,
        skill_fragments: &str,
        output: &mut dyn Output,
    ) -> Result<String> {
        self.conversation.messages.push(Message::user(
            "You have reached the execution budget and must stop now. \
             Please provide a brief summary of:\n\
             1. What you have accomplished so far\n\
             2. What still needs to be done\n\
             3. Any relevant partial results\n\n\
             Do NOT call any tools. Just summarize.",
        ));

        if !self.conversation.token_budget.has_budget() {
            return Ok(
                "Stopped at the iteration limit; no model budget remains for a summary.".into(),
            );
        }
        let messages = self.conversation.messages.clone();
        let system = self.system_prompt.clone();
        let assistant_msg = self
            .auxiliary_completion(&messages, &system, skill_fragments, output)
            .await?;
        let text = assistant_msg.last_text().unwrap_or_default().to_string();
        self.conversation.messages.push(assistant_msg);
        Ok(text)
    }

    pub(super) fn budgeted_config(&self) -> crate::llm::CompletionConfig {
        let mut config = self.config.clone();
        if let Some(max) = self.conversation.token_budget.max_output_tokens {
            config.max_tokens = config.max_tokens.min(
                max.saturating_sub(self.conversation.token_budget.output_tokens_used)
                    .min(u32::MAX as usize) as u32,
            );
        }
        config
    }

    /// Shared accounting and protocol path for compaction and final summaries.
    pub(super) async fn auxiliary_completion(
        &mut self,
        messages: &[Message],
        system: &str,
        suffix: &str,
        output: &mut dyn Output,
    ) -> Result<Message> {
        if !self.conversation.token_budget.has_budget() {
            return Err(DysonError::Llm("token budget exhausted".into()));
        }
        let iteration = usize::MAX;
        self.try_emit_run_event(dyson_harness::protocol::RunEventKind::LlmAttemptStarted {
            iteration,
            attempt: 0,
        })?;
        let mut config = self.budgeted_config();
        let input_estimate = messages.iter().map(Message::estimate_tokens).sum::<usize>()
            + dyson_core::message::estimate_text_tokens(system)
            + dyson_core::message::estimate_text_tokens(suffix);
        let (reservation, max_output) = super::task::budget::Reservation::reserve(
            self.tool_context.harness.budget.clone(),
            &config.model,
            input_estimate as u64,
            config.max_tokens,
        )?;
        config.max_tokens = max_output;
        self.tool_context.harness.checkpoint()?;
        let mut observed_completion = false;
        let result = async {
            let response = super::task::budget::ACTIVE
                .scope(
                    self.tool_context.harness.clone(),
                    self.client.access()?.stream(
                        messages,
                        system,
                        suffix,
                        &[] as &[ToolDefinition],
                        &std::collections::HashMap::new(),
                        &config,
                    ),
                )
                .await?;
            if let Some(tokens) = response.input_tokens {
                self.conversation.token_budget.record_input(tokens);
            }
            let observed_input = response.input_tokens;
            let (message, calls, tokens, stop) =
                super::stream_handler::process_stream(response.stream, output).await?;
            reservation.settle(observed_input, tokens);
            self.tool_context.harness.checkpoint()?;
            let _ = self.conversation.token_budget.record(tokens);
            observed_completion = true;
            self.try_emit_run_event(dyson_harness::protocol::RunEventKind::LlmAttemptCompleted {
                iteration,
                output_tokens: tokens,
                tool_calls: calls.len(),
            })?;
            if stop == crate::llm::stream::StopReason::MaxTokens || !calls.is_empty() {
                return Err(DysonError::Llm(
                    "Auxiliary response was incomplete; original context retained".into(),
                ));
            }
            Ok(message)
        }
        .await;
        if result.is_err() && !observed_completion {
            self.conversation.token_budget.llm_calls += 1;
            // Failed requests still consume an attempt, even without provider usage.
            self.emit_run_event(dyson_harness::protocol::RunEventKind::LlmAttemptFailed {
                iteration,
                error_kind: "auxiliary".into(),
                retryable: false,
                after_tool_use: false,
            });
        }
        result
    }

    /// If the tool output yielded a human-input gate, transition to waiting
    /// (or convert to an error when durable history is unavailable).
    /// Returns `Ok(true)` if the run yielded and callers should return early.
    fn try_yield_human_input(
        &mut self,
        result: &mut Result<(ToolOutput, std::time::Duration)>,
        output: &mut dyn Output,
    ) -> Result<bool> {
        let Ok((out, _)) = result else {
            return Ok(false);
        };
        let Some(request) = out.human_input.take() else {
            return Ok(false);
        };
        if self.history_backend.is_none() {
            *out = ToolOutput::error(
                "Durable history is required for human input. Ask the user in your response instead.",
            );
            return Ok(false);
        }
        let notification = request.clone();
        self.last_run_status = dyson_harness::protocol::RunStatus::WaitingForInput;
        self.transition(super::continuation::Transition::Wait(request))?;
        if let Err(error) = output.human_input_requested(&notification) {
            tracing::warn!(%error, "question delivery failed; durable request remains available");
        }
        Ok(true)
    }

    fn format_tool_result_message(
        &self,
        call: &ToolCall,
        result: &Result<(ToolOutput, std::time::Duration)>,
    ) -> Message {
        match result {
            Ok((tool_output, duration)) => Message::tool_result(
                &call.id,
                &format!(
                    "{}{}{}",
                    self.formatter
                        .format(call, tool_output, *duration)
                        .to_llm_message(),
                    tool_output
                        .metadata
                        .as_ref()
                        .and_then(|m| m.get("evidence_id"))
                        .and_then(serde_json::Value::as_str)
                        .map_or_else(String::new, |id| format!(
                            "\n[Evidence: {id}; retrieve original with task_control evidence]"
                        )),
                    tool_output
                        .metadata
                        .as_ref()
                        .and_then(|m| m.get("run_outcome"))
                        .map_or_else(String::new, |outcome| format!(
                            "\n[Subagent outcome: {}]",
                            serde_json::json!({
                                "status": outcome["status"],
                                "run_id": outcome["run_id"],
                                "warnings": outcome["warnings"],
                                "task": outcome["task"]
                            })
                        ))
                ),
                tool_output.is_error,
            ),
            Err(e) => {
                self.run_warnings
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .push(e.to_string());
                Message::tool_result(&call.id, &e.to_string(), true)
            }
        }
    }

    fn track_tool_progress(
        &mut self,
        call: &ToolCall,
        result: &Result<(ToolOutput, std::time::Duration)>,
    ) {
        let key = format!("{}:{}", call.name, call.input);
        if result.as_ref().map_or(true, |(out, _)| out.is_error) {
            let count = self.repeated_failures.entry(key).or_default();
            *count += 1;
            if *count == 3 {
                self.conversation.messages.push(Message::user("NO PROGRESS: this invocation has failed three times. Inspect the failure, change approach, or report the concrete blocker; identical retries are now withheld."));
            }
            return;
        }
        self.repeated_failures.remove(&key);
        if let Ok((out, _)) = result {
            use sha2::Digest as _;
            let digest = format!("{:x}", sha2::Sha256::digest(out.content.as_bytes()));
            let entry = self
                .repeated_observations
                .entry(key)
                .or_insert_with(|| (digest.clone(), 0));
            if entry.0 != digest {
                *entry = (digest, 0);
            }
            entry.1 += 1;
            if entry.1 == 5 {
                self.conversation.messages.push(Message::user("NO PROGRESS: five identical observations from the same invocation. Use the evidence already collected and change approach. Continue polling only if waiting for a known external state change."));
            }
        }
    }

    fn deliver_tool_output(&self, tool_output: &ToolOutput, output: &mut dyn Output) {
        if let Err(error) = output.tool_result(tool_output) {
            self.run_warnings
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(format!("Tool result delivery failed: {error}"));
        }
        forward_tool_files(&tool_output.files, output);
        forward_tool_side_channels(tool_output, output);
    }

    /// Process a tool execution result: render to output, format for the LLM,
    /// send attached files, and append the tool_result message to history.
    fn handle_tool_result(
        &mut self,
        call: &ToolCall,
        mut result: Result<(ToolOutput, std::time::Duration)>,
        output: &mut dyn Output,
    ) -> Result<()> {
        if self.try_yield_human_input(&mut result, output)? {
            return Ok(());
        }
        let tool_result_msg = self.format_tool_result_message(call, &result);
        self.track_tool_progress(call, &result);
        self.conversation.messages.push(tool_result_msg);
        self.transition(super::continuation::Transition::Observed(call.id.clone()))?;
        self.persist();
        if let Ok((ref tool_output, _duration)) = result {
            self.deliver_tool_output(tool_output, output);
        }
        Ok(())
    }

    pub(super) async fn execute_tool_call_durable(
        &self,
        call: &ToolCall,
    ) -> Result<(ToolOutput, std::time::Duration)> {
        if let Some(saved) = self.saved_dispatch(call)? {
            return Ok(saved);
        }
        self.save_dispatch(call, None)?;
        let result = self.execute_tool_call_timed(call).await;
        if result
            .as_ref()
            .is_ok_and(|(out, _)| out.human_input.is_some())
        {
            // A tool that yielded a durable human-input gate has not performed
            // its external side effect yet; mark the receipt yielded so resume
            // can re-execute it cleanly after operator approval.
            self.save_dispatch_yielded(call)?;
        } else {
            self.save_dispatch(call, Some(&result))?;
        }
        result
    }

    /// Execute a single tool call with timing and structured logging.
    ///
    /// This is the concurrent-safe entry point — it doesn't touch `output`
    /// (which is `&mut` and can't be shared across futures).  The caller
    /// handles output rendering after all futures resolve.
    ///
    /// Returns the tool output paired with the wall-clock execution duration
    /// so the caller can thread it to the result formatter.
    #[tracing::instrument(target = "dyson_otel", name = "tool.execute", skip_all, fields(langfuse.observation.type = "tool", session.id = self.tool_context.current_chat_id.as_deref(), gen_ai.tool.name = %call.name, gen_ai.tool.call.id = %call.id, otel.status_code = tracing::field::Empty))]
    async fn execute_tool_call_timed(
        &self,
        call: &ToolCall,
    ) -> Result<(ToolOutput, std::time::Duration)> {
        if tracing::enabled!(tracing::Level::INFO) {
            let input_str = call.input.to_string();
            let input_preview = super::result_formatter::preview(&input_str, 500);
            tracing::info!(
                tool = call.name,
                id = call.id,
                input = input_preview,
                "executing tool call"
            );
        }
        // Liveness signal for the Activity tab's stale-cleanup.  A
        // tool call means this chat's Running entries are still doing
        // work; reset their idle counters so they don't get reaped.
        if let Some(activity) = &self.tool_context.activity {
            activity.touch();
        }
        // Fail closed: an unregistered name never reaches hooks or the
        // sandbox, where a Redirect could route it to some other tool.
        let Some(tool) = self.tool_registry.get(&call.name) else {
            tracing::warn!(tool = call.name, "unknown tool");
            return Ok((
                ToolOutput::error(format!("Unknown tool '{}'", call.name)),
                std::time::Duration::ZERO,
            ));
        };
        let scheduled_plan = tool.execution_plan(&call.input, &self.tool_context);
        // -- Pre-tool hooks --
        let effective_call;
        let call = if !self.tool_hooks.is_empty() {
            use crate::tool_hooks::{HookDecision, ToolHookEvent, dispatch_hooks};
            let decision = dispatch_hooks(&self.tool_hooks, &ToolHookEvent::PreToolUse { call });
            match decision {
                HookDecision::Block { reason } => {
                    tracing::info!(
                        tool = call.name,
                        reason = reason,
                        "tool call blocked by hook"
                    );
                    return Ok((
                        ToolOutput::error(format!("Blocked by hook: {reason}")),
                        std::time::Duration::ZERO,
                    ));
                }
                HookDecision::Modify { input } => {
                    // Input rewriting must not mint a second protocol id: the
                    // provider is waiting for a result tied to the original
                    // tool_use id, and journal/UI correlation uses it too.
                    effective_call = ToolCall {
                        id: call.id.clone(),
                        name: call.name.clone(),
                        input,
                    };
                    &effective_call
                }
                HookDecision::Allow => call,
            }
        } else {
            call
        };

        crate::telemetry::record_content("langfuse.observation.input", &call.input);
        let tool_start = std::time::Instant::now();
        let result = self.execute_tool_call(call, &scheduled_plan).await;
        if let Ok(output) = &result {
            crate::telemetry::record_content(
                "langfuse.observation.output",
                &serde_json::Value::String(output.content.clone()),
            );
        }
        if result.as_ref().map_or(true, |output| output.is_error) {
            tracing::Span::current().record("otel.status_code", "ERROR");
        }
        let duration = tool_start.elapsed();
        let tool_ms = duration.as_millis();

        // -- Post-tool hooks --
        if !self.tool_hooks.is_empty() {
            use crate::tool_hooks::{ToolHookEvent, dispatch_hooks};
            match &result {
                Ok(output) => {
                    dispatch_hooks(
                        &self.tool_hooks,
                        &ToolHookEvent::PostToolUse { output, duration },
                    );
                }
                Err(e) => {
                    let err = dyson_core::error::DysonError::Tool {
                        tool: call.name.clone(),
                        message: e.to_string(),
                    };
                    dispatch_hooks(
                        &self.tool_hooks,
                        &ToolHookEvent::PostToolUseFailure { error: &err },
                    );
                }
            }
        }

        match &result {
            Ok(out) => {
                let output_preview = super::result_formatter::preview(&out.content, 500);
                tracing::info!(
                    tool = call.name,
                    duration_ms = tool_ms,
                    is_error = out.is_error,
                    output_len = out.content.len(),
                    output_preview = output_preview,
                    "tool call finished"
                );
            }
            Err(e) => tracing::error!(
                tool = call.name,
                duration_ms = tool_ms,
                error = %e,
                "tool call failed"
            ),
        }
        result.map(|out| (out, duration))
    }

    /// Notify the owning skill that one of its tools was executed.
    ///
    /// Errors are logged but don't interrupt the agent loop — after_tool
    /// is observational, not control flow.
    async fn notify_after_tool(&self, tool_name: &str, output: &ToolOutput) {
        if let Some(skill_idx) = self.tool_registry.skill_index(tool_name)
            && let Err(e) = self.skills[skill_idx].after_tool(tool_name, output).await
        {
            tracing::warn!(
                skill = self.skills[skill_idx].name(),
                tool = tool_name,
                error = %e,
                "skill after_tool hook failed"
            );
        }
    }

    async fn dispatch_sandbox_decision(
        &self,
        call: &ToolCall,
        decision: SandboxDecision,
        ctx: &ToolContext,
        scheduled_plan: &ToolExecutionPlan,
    ) -> Result<ToolOutput> {
        match decision {
            SandboxDecision::Allow { input } => {
                self.run_named_tool(&call.name, &input, ctx, scheduled_plan)
                    .await
            }

            SandboxDecision::Deny { reason } => {
                tracing::info!(
                    tool = call.name,
                    reason = reason,
                    "tool call denied by sandbox"
                );
                let tool_output = ToolOutput::error(format!("Denied by sandbox: {reason}"));
                Ok(tool_output)
            }

            SandboxDecision::Redirect { tool_name, input } => {
                tracing::info!(
                    original = call.name,
                    redirected = tool_name,
                    "tool call redirected by sandbox"
                );
                // The redirected call keeps the original `tool_use_id` — the
                // sandbox didn't change which message id the LLM is waiting on.
                self.run_named_tool(&tool_name, &input, ctx, scheduled_plan)
                    .await
            }
        }
    }

    /// Execute a single tool call, routing through the sandbox.
    ///
    /// ## Flow
    ///
    /// 1. `sandbox.check()` → Allow / Deny / Redirect
    /// 2. On Allow: look up tool → `tool.run()` → `sandbox.after()`
    /// 3. On Deny: return error ToolOutput
    /// 4. On Redirect: look up redirected tool → run it → `sandbox.after()`
    async fn execute_tool_call(
        &self,
        call: &ToolCall,
        scheduled_plan: &ToolExecutionPlan,
    ) -> Result<ToolOutput> {
        use sha2::Digest as _;
        let input_bytes = serde_json::to_vec(&call.input).unwrap_or_default();
        let input_sha256 = format!("{:x}", sha2::Sha256::digest(input_bytes));
        self.try_emit_run_event(dyson_harness::protocol::RunEventKind::ToolRequested {
            tool_use_id: call.id.clone(),
            tool_name: call.name.clone(),
            input_sha256,
        })?;
        // Per-call clone of the tool context so each tool sees its own
        // `tool_use_id`.  Cloning is cheap (Arcs and small primitives)
        // and is the only safe way to stamp per-call state when the
        // dispatch path is `&self` and parallel-friendly.  Subagent
        // tools propagate this id into `ChildSpawn.parent_tool_id` so
        // the inner agent's `CaptureOutput` can tag every nested SSE
        // event with its owning subagent box.
        let mut ctx = self.tool_context.clone();
        ctx.tool_use_id = Some(call.id.clone());
        // -- Ask the sandbox --
        //
        // Sandbox and tool-lookup errors are converted to error ToolOutputs
        // so they flow back to the LLM as tool_result messages instead of
        // crashing the agent loop.  A sandbox failure is not a fatal error —
        // the LLM should learn the tool was rejected and try something else.
        let decision = match self.sandbox.check(&call.name, &call.input, &ctx).await {
            Ok(d) => d,
            Err(e) => {
                tracing::warn!(tool = call.name, error = %e, "sandbox check failed");
                return Ok(ToolOutput::error(format!("Sandbox error: {e}")));
            }
        };

        self.dispatch_sandbox_decision(call, decision, &ctx, scheduled_plan)
            .await
    }

    /// Recover a pending provider-keyed operation without repeating its side effect.
    async fn lookup_pending_receipt(
        &self,
        tool: &dyn crate::tool::Tool,
        input: &serde_json::Value,
        ctx: &ToolContext,
        plan: &ToolExecutionPlan,
    ) -> Result<Option<ToolOutput>> {
        let name = tool.name();
        if plan.idempotency == crate::tool::Idempotency::Keyed
            && let Some(key) = tool.idempotency_key(input, ctx)
        {
            let receipt_key = super::task::digest(&format!("{name}:{key}"));
            let hash = super::task::digest(&super::task::canonical_json(input)?);
            if ctx.harness.receipt_pending(&receipt_key, &hash)? {
                let mut lookup_ctx = ctx.clone();
                lookup_ctx.idempotency_key = Some(key.clone());
                let timeout = std::time::Duration::from_millis(plan.timeout_ms.max(1)).min(
                    ctx.harness
                        .budget
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remaining_time()?,
                );
                if let Some(mut output) =
                    tokio::time::timeout(timeout, tool.lookup_result(&key, &lookup_ctx))
                        .await
                        .map_err(|_| DysonError::Llm("idempotency lookup timed out".into()))??
                {
                    // Provider lookup results need the same redaction as fresh results.
                    self.sandbox.after(name, input, &mut output).await?;
                    ctx.harness.receipt_write(
                        &receipt_key,
                        &hash,
                        Some(if output.is_error {
                            ToolOutput::error(output.content.clone())
                        } else {
                            ToolOutput::success(output.content.clone())
                        }),
                    )?;
                    for unknown in self.unresolved_tool_outcomes()? {
                        if unknown.effective_tool_name == name && unknown.idempotency_key == key {
                            self.reconcile_tool_outcome(
                                &unknown.run_id,
                                &unknown.tool_use_id,
                                "Provider result lookup confirmed this keyed operation",
                            )?;
                        }
                    }
                    return Ok(Some(output));
                }
                return Ok(Some(ToolOutput::error(
                    "Provider has not confirmed the prior keyed operation; execution withheld",
                )));
            }
        }
        Ok(None)
    }

    /// Enforce cyber-mode allowlist and registry lookup before validating
    /// tool inputs or plans.
    fn resolve_tool(
        &self,
        name: &str,
    ) -> std::result::Result<std::sync::Arc<dyn crate::tool::Tool>, Box<ToolOutput>> {
        if self.cyber_mode
            && !crate::cyber::is_cyber_tool_allowed(name, &self.cyber_remote_mcp_tools)
        {
            tracing::warn!(
                tool = name,
                "cyber mode: denied disallowed tool at dispatch"
            );
            return Err(Box::new(ToolOutput::error(format!(
                "Tool '{name}' is not permitted in cyber mode"
            ))));
        }

        let Some(tool) = self.tool_registry.get(name) else {
            tracing::warn!(tool = name, "unknown tool");
            return Err(Box::new(ToolOutput::error(format!(
                "Unknown tool '{name}'"
            ))));
        };

        Ok(std::sync::Arc::clone(tool))
    }

    /// Validate tool input against schema and ensure sandbox rewrites did not
    /// expand the scheduled execution plan.
    fn validate_tool_plan(
        tool: &dyn crate::tool::Tool,
        name: &str,
        input: &serde_json::Value,
        ctx: &ToolContext,
        scheduled_plan: &ToolExecutionPlan,
    ) -> std::result::Result<ToolExecutionPlan, Box<ToolOutput>> {
        if let Err(error) = crate::tool::validate_tool_input(&tool.input_schema(), input) {
            tracing::warn!(tool = name, error, "tool input failed schema validation");
            return Err(Box::new(ToolOutput::error(format!(
                "Invalid input for tool '{name}': {error}"
            ))));
        }

        let plan = tool.execution_plan(input, ctx);
        if !crate::tool::execution_plan_covers(scheduled_plan, &plan) {
            tracing::warn!(
                tool = name,
                "sandbox rewrite expanded the scheduled execution plan"
            );
            return Err(Box::new(ToolOutput::error(format!(
                "Policy rewrite for '{name}' changed its resource or side-effect footprint; execution was withheld to prevent an unsafe scheduling race"
            ))));
        }

        Ok(plan)
    }

    fn emit_tool_authorization_and_start(
        &self,
        name: &str,
        ctx: &ToolContext,
        plan: &ToolExecutionPlan,
    ) -> Result<()> {
        let authorized = dyson_harness::protocol::RunEventKind::ToolAuthorized {
            tool_use_id: ctx.tool_use_id.clone().unwrap_or_default(),
            effective_tool_name: name.to_string(),
            idempotency: plan.idempotency,
            timeout_ms: plan.timeout_ms,
        };
        let idempotency_key = format!(
            "{}:{}",
            self.active_run_id.0,
            ctx.tool_use_id.as_deref().unwrap_or("direct")
        );
        let tool_started = dyson_harness::protocol::RunEventKind::ToolStarted {
            tool_use_id: ctx.tool_use_id.clone().unwrap_or_default(),
            effective_tool_name: name.to_string(),
            idempotency_key: ctx.idempotency_key.clone().unwrap_or(idempotency_key),
        };
        // Both records precede execution, with no side effect between them.
        // One fsync preserves the replay contract without a redundant barrier.
        self.try_emit_run_events([authorized, tool_started])
    }

    async fn invoke_tool_with_timeout(
        &self,
        tool: &dyn crate::tool::Tool,
        name: &str,
        input: &serde_json::Value,
        ctx: &ToolContext,
        plan: &ToolExecutionPlan,
        keyed: bool,
    ) -> Result<Option<ToolOutput>> {
        let execution_timeout = std::time::Duration::from_millis(plan.timeout_ms.max(1)).min(
            ctx.harness
                .budget
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remaining_time()?,
        );
        match tokio::time::timeout(execution_timeout, tool.run(input, ctx)).await {
            Ok(Ok(out)) => Ok(Some(out)),
            Ok(Err(e)) if keyed => {
                self.try_emit_run_event(
                    dyson_harness::protocol::RunEventKind::ToolOutcomeUnknown {
                        tool_use_id: ctx.tool_use_id.clone().unwrap_or_default(),
                        effective_tool_name: name.into(),
                        reason: e.to_string(),
                    },
                )?;
                Err(e)
            }
            Ok(Err(e)) => Ok(Some(ToolOutput::error(e.to_string()))),
            Err(_) => Ok(None),
        }
    }

    fn record_tool_timeout(
        &self,
        name: &str,
        ctx: &ToolContext,
        timeout_ms: u64,
    ) -> Result<ToolOutput> {
        self.run_warnings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(format!(
                "Tool '{name}' timed out with an unknown outcome; reconcile before further mutations"
            ));
        self.try_emit_run_event(dyson_harness::protocol::RunEventKind::ToolOutcomeUnknown {
            tool_use_id: ctx.tool_use_id.clone().unwrap_or_default(),
            effective_tool_name: name.to_string(),
            reason: format!("execution exceeded {timeout_ms} ms deadline"),
        })?;
        Ok(ToolOutput::error(format!(
            "Tool '{name}' exceeded its {timeout_ms} ms execution deadline; side-effect outcome is unknown and the runtime will not retry it automatically"
        )))
    }

    async fn finalize_tool_output(
        &self,
        meta: &ToolFinalization<'_>,
        mut tool_output: ToolOutput,
    ) -> Result<ToolOutput> {
        let name = meta.name;
        let input = meta.input;
        let ctx = meta.ctx;
        if let Err(e) = self.sandbox.after(name, input, &mut tool_output).await {
            tracing::warn!(tool = name, error = %e, "sandbox after-hook failed");
            // Post-processing commonly performs redaction.  Returning the raw
            // output on failure would turn an observability problem into a
            // secret-disclosure path, so fail closed.
            tool_output = ToolOutput::error(format!(
                "Sandbox post-processing failed for '{name}'; output withheld"
            ));
        }

        if name != "task_control" {
            let evidence_id = ctx.harness.record(name, input, &tool_output, meta.plan)?;
            let mut metadata = tool_output
                .metadata
                .take()
                .unwrap_or_else(|| serde_json::json!({}));
            if let Some(object) = metadata.as_object_mut() {
                object.insert("evidence_id".into(), evidence_id.clone().into());
            }
            tool_output.metadata = Some(metadata);
        }
        if let Some(key) = meta.receipt_key {
            // Receipt is committed before reporting success; failure leaves an unknown operation.
            ctx.harness.receipt_write(
                key,
                meta.input_hash,
                Some(if tool_output.is_error {
                    ToolOutput::error(tool_output.content.clone())
                } else {
                    ToolOutput::success(tool_output.content.clone())
                }),
            )?;
        }
        self.notify_after_tool(name, &tool_output).await;

        self.try_emit_run_event(dyson_harness::protocol::RunEventKind::ToolFinished {
            tool_use_id: ctx.tool_use_id.clone().unwrap_or_default(),
            effective_tool_name: name.to_string(),
            is_error: tool_output.is_error,
            duration_ms: meta.started.elapsed().as_millis() as u64,
        })?;
        Ok(tool_output)
    }

    /// Look up `name`, run it with `input`, post-process through
    /// `sandbox.after`, and notify the owning skill.  Shared by the
    /// Allow and Redirect sandbox arms so post-processing stays identical.
    async fn run_named_tool(
        &self,
        name: &str,
        input: &serde_json::Value,
        ctx: &ToolContext,
        scheduled_plan: &ToolExecutionPlan,
    ) -> Result<ToolOutput> {
        let tool = match self.resolve_tool(name) {
            Ok(tool) => tool,
            Err(err_output) => return Ok(*err_output),
        };
        let plan = match Self::validate_tool_plan(tool.as_ref(), name, input, ctx, scheduled_plan) {
            Ok(plan) => plan,
            Err(err_output) => return Ok(*err_output),
        };
        if let Some(output) = self
            .lookup_pending_receipt(tool.as_ref(), input, ctx, &plan)
            .await?
        {
            return Ok(output);
        }
        let mutates = plan
            .resources
            .iter()
            .any(|r| r.access == crate::tool::ResourceAccess::Write);
        if mutates && !self.unresolved_tool_outcomes()?.is_empty() {
            return Ok(ToolOutput::error(
                "Mutation withheld: unresolved prior tool outcome requires explicit reconciliation. Use read-only tools to verify what happened.",
            ));
        }
        let mut lease = super::task::acquire(&plan, ctx).await?;
        let mut invocation_ctx = ctx.clone();
        invocation_ctx.harness.ancestors.push(lease.id);
        let ctx = &invocation_ctx;
        let keyed = plan.idempotency == crate::tool::Idempotency::Keyed;
        let (provider_key, receipt_key, input_hash) =
            match prepare_idempotency_receipt(tool.as_ref(), name, input, ctx, keyed)? {
                IdempotencyReceiptPrep::Cached(cached) => return Ok(*cached),
                IdempotencyReceiptPrep::Ready {
                    provider_key,
                    receipt_key,
                    input_hash,
                } => (provider_key, receipt_key, input_hash),
            };
        let mut invocation_ctx = ctx.clone();
        invocation_ctx.idempotency_key = provider_key;
        let ctx = &invocation_ctx;
        if mutates {
            ctx.harness.check_foreign_pending(&plan)?;
            ctx.harness.validate_observations(&plan)?;
            ctx.harness.prepare_mutation()?;
        }
        self.emit_tool_authorization_and_start(name, ctx, &plan)?;

        let run_call_id = format!(
            "{}:{}",
            self.active_run_id.0,
            ctx.tool_use_id.as_deref().unwrap_or("direct")
        );
        if mutates {
            lease.arm(run_call_id.clone());
            ctx.harness.mark_pending(&run_call_id, &plan)?;
        }
        let started = std::time::Instant::now();
        let tool_output = match self
            .invoke_tool_with_timeout(tool.as_ref(), name, input, ctx, &plan, keyed)
            .await?
        {
            Some(out) => out,
            None => {
                if mutates {
                    lease.quarantine(run_call_id);
                }
                return self.record_tool_timeout(name, ctx, plan.timeout_ms);
            }
        };

        let tool_output = self
            .finalize_tool_output(
                &ToolFinalization {
                    name,
                    input,
                    ctx,
                    plan: &plan,
                    receipt_key: receipt_key.as_deref(),
                    input_hash: &input_hash,
                    started,
                },
                tool_output,
            )
            .await?;
        lease.complete();
        if mutates {
            ctx.harness.clear_pending(&run_call_id)?;
        }

        Ok(tool_output)
    }
}

struct ToolFinalization<'a> {
    name: &'a str,
    input: &'a serde_json::Value,
    ctx: &'a ToolContext,
    plan: &'a ToolExecutionPlan,
    receipt_key: Option<&'a str>,
    input_hash: &'a str,
    started: std::time::Instant,
}

enum IdempotencyReceiptPrep {
    Cached(Box<ToolOutput>),
    Ready {
        provider_key: Option<String>,
        receipt_key: Option<String>,
        input_hash: String,
    },
}

fn prepare_idempotency_receipt(
    tool: &dyn crate::tool::Tool,
    name: &str,
    input: &serde_json::Value,
    ctx: &ToolContext,
    keyed: bool,
) -> Result<IdempotencyReceiptPrep> {
    let provider_key = if keyed {
        Some(
            tool.idempotency_key(input, ctx)
                .filter(|k| !k.trim().is_empty())
                .ok_or_else(|| {
                    DysonError::Llm("keyed tool did not supply a stable idempotency key".into())
                })?,
        )
    } else {
        None
    };
    let receipt_key = provider_key
        .as_ref()
        .map(|k| super::task::digest(&format!("{name}:{k}")));
    let input_hash = super::task::digest(&super::task::canonical_json(input)?);
    if let Some(key) = &receipt_key {
        if let Some(cached) = ctx.harness.receipt(key, &input_hash)? {
            return Ok(IdempotencyReceiptPrep::Cached(Box::new(cached)));
        }
        ctx.harness.receipt_write(key, &input_hash, None)?;
    }
    Ok(IdempotencyReceiptPrep::Ready {
        provider_key,
        receipt_key,
        input_hash,
    })
}

fn forward_tool_files(files: &[std::path::PathBuf], output: &mut dyn Output) {
    // Send any attached files to the user via the controller.
    for file_path in files {
        if let Err(e) = output.send_file(file_path) {
            tracing::warn!(
                path = %file_path.display(),
                error = %e,
                "failed to send file"
            );
        }
    }
}

fn forward_tool_side_channels(tool_output: &ToolOutput, output: &mut dyn Output) {
    // Forward any progress checkpoints emitted by the tool.
    // Side-channel: the default `Output::checkpoint` impl drops
    // them; controllers that want progress reporting override it.
    for cp in &tool_output.checkpoints {
        if let Err(e) = output.checkpoint(cp) {
            tracing::warn!(error = %e, "failed to deliver checkpoint");
        }
    }

    // Forward any artefacts (e.g. security-review reports)
    // emitted by the tool.  Side-channel — the LLM never
    // sees these; the HTTP controller renders them in the
    // Artefacts tab.  Other controllers drop them.
    for artefact in &tool_output.artefacts {
        if let Err(e) = output.send_artefact(artefact) {
            tracing::warn!(error = %e, "failed to deliver artefact");
        }
    }
}

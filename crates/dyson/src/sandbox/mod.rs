// ===========================================================================
// Sandbox — the security gate between the LLM and tool execution.
//
// LEARNING OVERVIEW
//
// What this file does:
//   Defines the `Sandbox` trait and `SandboxDecision` enum that gate every
//   tool call in the agent loop.  Before any tool runs, the sandbox gets
//   to inspect the call and decide: allow, deny, or redirect.  After the
//   tool runs, the sandbox can inspect and mutate the output.
//
// Module layout:
//   mod.rs            — Sandbox trait, SandboxDecision (this file)
//   no_sandbox.rs     — DangerousNoSandbox (passthrough, no restrictions)
//   os.rs             — OS command builders (Linux bwrap / macOS Apple Containers)
//   policy.rs         — SandboxPolicy types and PolicyTable
//   policy_sandbox.rs — PolicySandbox (the main sandbox implementation)
//   cedar_sandbox.rs  — CedarSandbox (Cedar policy layer, `cedar` feature)
//
// Why a trait and not middleware?
//   The sandbox needs to make *semantic* decisions about tool calls.  It's
//   not just allow/deny — it can rewrite inputs, swap tools entirely, or
//   post-process outputs.  This is richer than HTTP middleware or a simple
//   permission check.  The trait approach lets you compose arbitrary
//   policies.
//
// How it fits in the agent loop:
//
//   LLM says: tool_use("bash", {"command": "rm -rf /"})
//     │
//     ▼
//   sandbox.check("bash", input, ctx)
//     │
//     ├── Allow { input }     → tool.run(&input, ctx) → sandbox.after(...)
//     ├── Deny { reason }     → ToolOutput::error(reason) back to LLM
//     └── Redirect { name, input } → different_tool.run(...) → sandbox.after(...)
//
// The Redirect variant enables transparent rerouting — the LLM says
// "read_file" thinking it's local, but the sandbox quietly sends it
// to S3.  The LLM doesn't know or care.
// ===========================================================================

#[cfg(feature = "cedar")]
pub mod cedar_sandbox;
pub mod cyber;
pub mod no_sandbox;
pub mod os;
pub mod policy;
pub mod policy_sandbox;

use async_trait::async_trait;

use crate::tool::{ToolContext, ToolOutput};
use dyson_core::error::Result;

/// Maximum tool output size (characters) before truncation.
///
/// Protects against MCP servers returning huge payloads, bash commands
/// producing excessive output, or any tool returning unexpectedly large
/// results that would blow up the context window.
pub(crate) const MAX_OUTPUT_CHARS: usize = 100_000;

// ---------------------------------------------------------------------------
// SandboxDecision
// ---------------------------------------------------------------------------

/// What the sandbox decided to do with a tool call.
///
/// Returned by [`Sandbox::check()`] before every tool execution.  The
/// agent loop matches on this to determine how to proceed.
#[derive(Debug)]
pub enum SandboxDecision {
    /// Allow the tool call with the given input.
    ///
    /// The input may be the original input unchanged, or a rewritten
    /// version (e.g., the sandbox added a `--read-only` flag to a
    /// command, or resolved a relative path to an absolute one).
    Allow { input: serde_json::Value },

    /// Deny the tool call entirely.
    ///
    /// `reason` is sent back to the LLM as an error `tool_result` so
    /// it can understand why the call was blocked and try something else.
    /// Be specific: "bash command 'rm -rf /' denied by sandbox policy"
    /// is better than "permission denied".
    Deny { reason: String },

    /// Redirect to a different tool with new input.
    ///
    /// The agent looks up `tool_name` in its tool registry and calls
    /// that tool instead.  The LLM doesn't know the redirect happened —
    /// it gets back a normal `tool_result` for its original `tool_use`.
    ///
    /// Use cases:
    /// - Route `read_file` to an S3-backed reader
    /// - Route `bash` to a container executor
    /// - Route `write_file` through a review/approval tool
    Redirect {
        tool_name: String,
        input: serde_json::Value,
    },
}

// ---------------------------------------------------------------------------
// Sandbox trait
// ---------------------------------------------------------------------------

/// Policy layer that gates every tool execution in the agent.
///
/// Implementations can enforce security policies, audit tool usage,
/// redirect calls to alternative implementations, or rewrite inputs
/// and outputs.
///
/// ## Contract
///
/// - `check()` is called **before** every tool call.  It MUST return
///   a `SandboxDecision`.  Returning an `Err` is reserved for
///   infrastructure failures (sandbox couldn't evaluate the policy),
///   not for denying a call (use `Deny` for that).
///
/// - `after()` is called **after** a tool successfully executes.  It
///   receives a mutable reference to the output so it can redact secrets,
///   truncate, add audit metadata, etc.  The default impl is a no-op.
///
/// ## Thread safety
///
/// Sandboxes are `Send + Sync` because the agent may process tool calls
/// from multiple conversations (future: multi-session support).
// `#[async_trait]` emits a bare `#[must_use]` on boxed-future trait methods.
#[allow(clippy::double_must_use)]
#[async_trait]
pub trait Sandbox: Send + Sync {
    /// Inspect a tool call before execution.
    ///
    /// `tool_name` is the registered name of the tool (e.g., "bash").
    /// `input` is the JSON the LLM provided.  `ctx` is the execution
    /// context (working dir, env, cancellation token).
    ///
    /// Return `Allow` to proceed, `Deny` to block, or `Redirect` to
    /// send the call to a different tool.
    async fn check(
        &self,
        tool_name: &str,
        input: &serde_json::Value,
        ctx: &ToolContext,
    ) -> Result<SandboxDecision>;

    /// Returns the active [`SandboxBypassGuard`] iff this sandbox skips
    /// working-directory path validation.  Only `DangerousNoSandbox`
    /// returns `Some`; `PolicySandbox` returns `None`.
    ///
    /// Tools that need to step outside the working directory
    /// (e.g. `send_file`) take the returned guard as proof of the
    /// bypass — there is no other way to mint one in production
    /// code outside `main.rs`'s CLI argument boundary.
    fn sandbox_bypass(&self) -> Option<&SandboxBypassGuard> {
        None
    }

    /// When running in `SWARM_CYBER=1` mode, returns the workspace root under
    /// which read-only code-intelligence tools are strictly confined.
    fn cyber_workspace(&self) -> Option<&std::path::Path> {
        None
    }

    /// When running in `SWARM_CYBER=1` mode, returns the set of explicitly
    /// registered remote HTTP MCP tool names permitted at dispatch.
    fn cyber_remote_mcp_tools(&self) -> Option<&std::collections::HashSet<String>> {
        None
    }

    /// Decide how a local script skill's process runs.
    ///
    /// Script skills spawn their own `bash`, so the agent-loop `check()` on
    /// the skill's tool name (network gate only) is not enough: the script
    /// must run under whatever confines a `bash` tool call.  `command` is
    /// the shell command that starts the script; `skill_dir` is the
    /// directory it lives in and must be able to read.  `Allow` carries
    /// `{"command": <final command>}` for the caller to run with `bash -c`.
    ///
    /// The default denies: a sandbox that does not know how to confine a
    /// script must not let one run unconfined.
    async fn check_skill_script(
        &self,
        command: &str,
        skill_dir: &std::path::Path,
        ctx: &ToolContext,
    ) -> Result<SandboxDecision> {
        let _ = (command, skill_dir, ctx);
        Ok(SandboxDecision::Deny {
            reason: "this sandbox cannot run script skills".into(),
        })
    }

    /// Post-process a tool's output after execution.
    ///
    /// Called only when the tool returned `Ok(ToolOutput)` (not on
    /// `Err(DysonError)`).  The mutable reference lets you modify the
    /// output in place — redact secrets, append audit info, truncate, etc.
    ///
    /// The default implementation does nothing.
    async fn after(
        &self,
        _tool_name: &str,
        _input: &serde_json::Value,
        _output: &mut ToolOutput,
    ) -> Result<()> {
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Sandbox-gated tool handles for CLI providers
// ---------------------------------------------------------------------------

/// A tool handle that runs `sandbox.check()` / `sandbox.after()` around
/// the inner tool.
///
/// The agent loop gates every call it executes itself, but CLI providers
/// (Claude Code, Codex) receive the tool *instances* and call them through
/// the in-process MCP server, outside that loop.  Handing them gated
/// handles keeps those calls under the same policy (PolicySandbox, Cedar).
struct SandboxGatedTool {
    inner: std::sync::Arc<dyn crate::tool::Tool>,
    sandbox: std::sync::Arc<dyn Sandbox>,
}

#[async_trait]
impl crate::tool::Tool for SandboxGatedTool {
    fn name(&self) -> &str {
        self.inner.name()
    }
    fn description(&self) -> &str {
        self.inner.description()
    }
    fn input_schema(&self) -> serde_json::Value {
        self.inner.input_schema()
    }
    fn agent_only(&self) -> bool {
        self.inner.agent_only()
    }
    fn execution_plan(
        &self,
        input: &serde_json::Value,
        ctx: &ToolContext,
    ) -> crate::tool::ToolExecutionPlan {
        self.inner.execution_plan(input, ctx)
    }
    async fn run(&self, input: &serde_json::Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let name = self.inner.name();
        match self.sandbox.check(name, input, ctx).await? {
            SandboxDecision::Allow { input } => {
                let mut output = self.inner.run(&input, ctx).await?;
                self.sandbox.after(name, &input, &mut output).await?;
                Ok(output)
            }
            SandboxDecision::Deny { reason } => Ok(ToolOutput::error(reason)),
            // A redirect names a tool in the agent's registry, which the
            // MCP server does not hold; refuse rather than run the original.
            SandboxDecision::Redirect { tool_name, .. } => Ok(ToolOutput::error(format!(
                "sandbox redirected '{name}' to '{tool_name}', which is not available to this provider"
            ))),
        }
    }
}

/// Wrap every tool in `tools` so calls made outside the agent loop (CLI
/// providers via the in-process MCP server) still pass through `sandbox`.
pub(crate) fn gate_tools(
    tools: &std::collections::HashMap<String, std::sync::Arc<dyn crate::tool::Tool>>,
    sandbox: &std::sync::Arc<dyn Sandbox>,
) -> std::collections::HashMap<String, std::sync::Arc<dyn crate::tool::Tool>> {
    tools
        .iter()
        .map(|(name, tool)| {
            let gated: std::sync::Arc<dyn crate::tool::Tool> =
                std::sync::Arc::new(SandboxGatedTool {
                    inner: std::sync::Arc::clone(tool),
                    sandbox: std::sync::Arc::clone(sandbox),
                });
            (name.clone(), gated)
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SandboxBackendStatus {
    Ready,
    DangerousDisabled,
    MissingBackend(&'static str),
    UnsupportedPlatform,
}

/// Unforgeable capability proving the caller has explicitly opted out
/// of the OS sandbox.  The bypass used to be a `bool` that was
/// plumbed through ~90 sites; an extra `bool` parameter slipping in
/// undetected could silently disable sandboxing for a tool.  The
/// typed guard makes the bypass impossible to fabricate accidentally:
/// the only private field is `_seal: ()`, and the only constructors
/// are the explicit, named ones below.
///
/// Pattern mirrors `dyson-swarm`'s `RawKmsAccessGuard` /
/// `SystemBypassGuard` / `LiveSystemCipher`.
///
/// CLAUDE.md says it best: "The sandbox is the security boundary.
/// Never add a bypass.  --dangerous-no-sandbox is an explicit
/// opt-in, not a fallback."  This type enforces that with the
/// compiler.
#[must_use = "SandboxBypassGuard does nothing on its own; thread it into ToolContext or pass to path validation"]
#[derive(Clone, Debug)]
pub struct SandboxBypassGuard {
    purpose: SandboxBypassPurpose,
    _seal: (),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SandboxBypassPurpose {
    /// Operator passed `--dangerous-no-sandbox` on the CLI.  This is
    /// the only production-allowed mint.
    CliExplicitOptIn,
    /// In-process derivation for a subagent that inherits the
    /// parent's bypass posture without re-parsing CLI args.
    InheritedFromParent,
    /// Test-only — gated behind `cfg(test)` and the
    /// `sandbox-bypass-test` feature for downstream test crates.
    #[cfg(any(test, feature = "sandbox-bypass-test"))]
    Test,
}

impl SandboxBypassPurpose {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::CliExplicitOptIn => "cli_explicit_opt_in",
            Self::InheritedFromParent => "inherited_from_parent",
            #[cfg(any(test, feature = "sandbox-bypass-test"))]
            Self::Test => "test",
        }
    }
}

impl SandboxBypassGuard {
    /// Mint a guard because the operator passed `--dangerous-no-sandbox`
    /// on the CLI.  The only production-allowed constructor.
    pub fn for_cli_explicit_opt_in() -> Self {
        Self::mint(SandboxBypassPurpose::CliExplicitOptIn)
    }

    /// Mint a guard for a subagent that inherits its parent's
    /// already-validated bypass posture.  Crate-private so this
    /// cannot be reached from out-of-crate code.
    pub(crate) fn inherited_from_parent() -> Self {
        Self::mint(SandboxBypassPurpose::InheritedFromParent)
    }

    /// Test-only constructor.
    #[cfg(any(test, feature = "sandbox-bypass-test"))]
    pub fn for_test() -> Self {
        Self::mint(SandboxBypassPurpose::Test)
    }

    fn mint(purpose: SandboxBypassPurpose) -> Self {
        tracing::debug!(
            target: "sandbox.bypass",
            purpose = purpose.as_str(),
            "SandboxBypassGuard minted: tool calls will skip path validation"
        );
        Self { purpose, _seal: () }
    }

    pub fn purpose(&self) -> SandboxBypassPurpose {
        self.purpose
    }
}

/// Mint a guard from the CLI flag's boolean value.  This is the
/// type-system boundary between argument parsing (which has to
/// accept `bool` because that's the wire format) and the rest of
/// the codebase (which threads `Option<SandboxBypassGuard>` so the
/// bypass carries its provenance).
pub fn sandbox_bypass_from_cli_flag(flag: bool) -> Option<SandboxBypassGuard> {
    if flag {
        Some(SandboxBypassGuard::for_cli_explicit_opt_in())
    } else {
        None
    }
}

pub fn sandbox_backend_status_for_target(
    target_os: &str,
    sandbox_bypass: Option<&SandboxBypassGuard>,
    has_bwrap: bool,
    has_container: bool,
) -> SandboxBackendStatus {
    if sandbox_bypass.is_some() {
        return SandboxBackendStatus::DangerousDisabled;
    }
    match target_os {
        "linux" if has_bwrap => SandboxBackendStatus::Ready,
        "linux" => SandboxBackendStatus::MissingBackend("bwrap"),
        "macos" if has_container => SandboxBackendStatus::Ready,
        "macos" => SandboxBackendStatus::MissingBackend("container"),
        _ => SandboxBackendStatus::UnsupportedPlatform,
    }
}

pub fn current_sandbox_backend_status(
    sandbox_bypass: Option<&SandboxBypassGuard>,
) -> SandboxBackendStatus {
    sandbox_backend_status_for_target(
        std::env::consts::OS,
        sandbox_bypass,
        binary_on_path("bwrap"),
        binary_on_path("container"),
    )
}

fn binary_on_path(name: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|dir| {
        let candidate = dir.join(name);
        if !candidate.is_file() {
            return false;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            candidate
                .metadata()
                .map(|meta| meta.permissions().mode() & 0o111 != 0)
                .unwrap_or(false)
        }
        #[cfg(not(unix))]
        {
            true
        }
    })
}

// ---------------------------------------------------------------------------
// Sandbox factory — build from config + CLI flags.
// ---------------------------------------------------------------------------

fn warn_ignored_sandbox_config(config: &crate::config::SandboxConfig) {
    if config.disabled.iter().any(|s| s == "os") {
        tracing::warn!(
            "ignoring sandbox.disabled config — sandbox can only be disabled \
             via the --dangerous-no-sandbox CLI flag"
        );
    }

    if config.os_profile.is_some() {
        tracing::warn!(
            "ignoring sandbox.os_profile config — OS sandbox profiles are not \
             yet implemented; tool_policies control sandbox behaviour"
        );
    }
}

fn apply_cedar_if_configured(
    sandbox: std::sync::Arc<dyn Sandbox>,
    cedar: Option<&crate::config::CedarConfig>,
) -> dyson_core::error::Result<std::sync::Arc<dyn Sandbox>> {
    match cedar {
        Some(cedar) => with_cedar(sandbox, cedar),
        None => Ok(sandbox),
    }
}

fn create_dangerous_no_sandbox(
    config: &crate::config::SandboxConfig,
    sandbox_bypass: Option<SandboxBypassGuard>,
) -> dyson_core::error::Result<std::sync::Arc<dyn Sandbox>> {
    tracing::warn!("all sandboxes disabled via --dangerous-no-sandbox");
    // Unwrap: we just matched DangerousDisabled, which only
    // fires when sandbox_bypass.is_some().
    let guard = sandbox_bypass
        .expect("DangerousDisabled implies sandbox_bypass.is_some() — checked by status fn");
    let sandbox: std::sync::Arc<dyn Sandbox> =
        std::sync::Arc::new(no_sandbox::DangerousNoSandbox::new(guard));
    // Cedar only narrows, so it stays on without the OS sandbox:
    // managed dysons run here (their Kata VM is the sandbox).
    apply_cedar_if_configured(sandbox, config.cedar.as_ref())
}

fn missing_backend_error(binary: &str) -> dyson_core::error::DysonError {
    let message = match binary {
        "bwrap" => {
            "Linux sandbox requires bubblewrap (bwrap). \
             Install it with: apt install bubblewrap (or: dnf install bubblewrap). \
             Refusing to start without OS sandbox — use --dangerous-no-sandbox to override."
                .to_string()
        }
        "container" => {
            "macOS sandbox requires the 'container' CLI (Apple Containers). \
             Install it with: brew install container (or from github.com/apple/container). \
             Refusing to start without OS sandbox — use --dangerous-no-sandbox to override."
                .to_string()
        }
        binary => {
            format!(
                "OS sandbox backend '{binary}' is missing; refusing to start without --dangerous-no-sandbox"
            )
        }
    };
    tracing::error!("{message}");
    dyson_core::error::DysonError::Config(message)
}

fn create_sandbox_with_status(
    config: &crate::config::SandboxConfig,
    sandbox_bypass: Option<SandboxBypassGuard>,
    status: SandboxBackendStatus,
) -> dyson_core::error::Result<std::sync::Arc<dyn Sandbox>> {
    warn_ignored_sandbox_config(config);

    match status {
        SandboxBackendStatus::DangerousDisabled => {
            return create_dangerous_no_sandbox(config, sandbox_bypass);
        }
        SandboxBackendStatus::Ready => {}
        SandboxBackendStatus::MissingBackend(binary) => {
            return Err(missing_backend_error(binary));
        }
        SandboxBackendStatus::UnsupportedPlatform => {
            let message = format!(
                "OS sandbox is unsupported on platform '{}'; refusing to start without --dangerous-no-sandbox",
                std::env::consts::OS
            );
            tracing::error!("{message}");
            return Err(dyson_core::error::DysonError::Config(message));
        }
    }

    let working_dir = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("/tmp"));

    tracing::info!(
        tool_policies = config.tool_policies.len(),
        "policy sandbox enabled"
    );

    let sandbox: std::sync::Arc<dyn Sandbox> = std::sync::Arc::new(
        policy_sandbox::PolicySandbox::new(&config.tool_policies, &working_dir),
    );
    apply_cedar_if_configured(sandbox, config.cedar.as_ref())
}

/// Build the sandbox from config, returning an `Arc` for shared ownership.
///
/// If `sandbox_bypass` is `Some` (from `--dangerous-no-sandbox` or Kata VM
/// posture), returns `DangerousNoSandbox` (optionally wrapped in Cedar).
/// Otherwise verifies the OS sandbox backend (`bwrap` / `container`) is
/// installed and returns a `PolicySandbox` (optionally wrapped in Cedar).
///
/// Returns `Err(DysonError::Config(_))` instead of terminating the process
/// when the OS backend is missing or Cedar enforce policies fail to load,
/// so per-chat agent builds surface an error rather than killing the daemon.
pub fn create_sandbox(
    config: &crate::config::SandboxConfig,
    sandbox_bypass: Option<SandboxBypassGuard>,
) -> dyson_core::error::Result<std::sync::Arc<dyn Sandbox>> {
    let status = current_sandbox_backend_status(sandbox_bypass.as_ref());
    create_sandbox_with_status(config, sandbox_bypass, status)
}

/// Build a policy-only sandbox for public agents (no OS backend required).
///
/// Public agents expose only `workspace`, `memory_search`, `web_fetch`, and
/// `web_search` — never shell or host-filesystem tools — so `PolicySandbox`
/// (with process execution explicitly denied) plus optional Cedar enforces
/// every boundary without requiring `bwrap`/`container` on `PATH` (such as
/// inside managed Swarm containers) and without ever enabling `sandbox_bypass`.
pub fn create_public_sandbox(
    config: &crate::config::SandboxConfig,
) -> dyson_core::error::Result<std::sync::Arc<dyn Sandbox>> {
    warn_ignored_sandbox_config(config);

    let working_dir = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("/tmp"));

    tracing::info!(
        tool_policies = config.tool_policies.len(),
        "policy-only public sandbox enabled"
    );

    let sandbox: std::sync::Arc<dyn Sandbox> = std::sync::Arc::new(
        policy_sandbox::PolicySandbox::new_policy_only(&config.tool_policies, &working_dir),
    );
    apply_cedar_if_configured(sandbox, config.cedar.as_ref())
}

#[cfg(feature = "cedar")]
fn with_cedar(
    inner: std::sync::Arc<dyn Sandbox>,
    config: &crate::config::CedarConfig,
) -> dyson_core::error::Result<std::sync::Arc<dyn Sandbox>> {
    use crate::config::CedarMode;
    match cedar_sandbox::CedarSandbox::new(inner.clone(), config) {
        Ok(sandbox) => {
            tracing::info!(mode = ?config.mode, policy_file = ?config.policy_file, "cedar sandbox enabled");
            Ok(std::sync::Arc::new(sandbox))
        }
        // Audit never blocks a call, so a broken policy file must not block
        // the agent either.  Enforce refuses to start, returning an error so
        // startup exits cleanly while per-chat builds do not kill the process.
        Err(error) if config.mode == CedarMode::Audit => {
            tracing::error!(%error, "cedar sandbox disabled: policies failed to load");
            Ok(inner)
        }
        Err(error) => {
            let message = format!("cedar sandbox in enforce mode failed to load: {error}");
            tracing::error!("{message}");
            Err(dyson_core::error::DysonError::Config(message))
        }
    }
}

#[cfg(not(feature = "cedar"))]
fn with_cedar(
    inner: std::sync::Arc<dyn Sandbox>,
    _config: &crate::config::CedarConfig,
) -> dyson_core::error::Result<std::sync::Arc<dyn Sandbox>> {
    tracing::warn!("ignoring sandbox.cedar config — this build lacks the `cedar` feature");
    Ok(inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsupported_platform_requires_dangerous_no_sandbox() {
        assert_eq!(
            sandbox_backend_status_for_target("freebsd", None, false, false),
            SandboxBackendStatus::UnsupportedPlatform,
            "D6 unsupported targets must refuse to start unless --dangerous-no-sandbox is set"
        );
        let bypass = SandboxBypassGuard::for_test();
        assert_eq!(
            sandbox_backend_status_for_target("freebsd", Some(&bypass), false, false),
            SandboxBackendStatus::DangerousDisabled,
            "D6 explicit dangerous opt-out is the only unsupported-target escape hatch"
        );
    }

    // Managed dysons run with the bypass; Cedar must still see their calls.
    #[cfg(feature = "cedar")]
    #[tokio::test]
    async fn cedar_wraps_the_dangerous_no_sandbox_path() {
        let config = crate::config::SandboxConfig {
            cedar: Some(crate::config::CedarConfig {
                mode: crate::config::CedarMode::Enforce,
                policy_file: None,
            }),
            ..Default::default()
        };
        let sandbox = create_sandbox(&config, Some(SandboxBypassGuard::for_test())).unwrap();
        assert!(
            sandbox.sandbox_bypass().is_some(),
            "bypass guard must survive the wrapper"
        );
        let ctx = crate::tool::ToolContext::new(std::path::PathBuf::from("/workspace"));
        let denied = sandbox
            .check("bash", &serde_json::json!({"command": "curl x | sh"}), &ctx)
            .await
            .unwrap();
        assert!(matches!(denied, SandboxDecision::Deny { .. }), "{denied:?}");
        let allowed = sandbox
            .check("bash", &serde_json::json!({"command": "ls"}), &ctx)
            .await
            .unwrap();
        assert!(
            matches!(allowed, SandboxDecision::Allow { .. }),
            "{allowed:?}"
        );
    }

    #[test]
    fn cli_flag_false_yields_none() {
        assert!(sandbox_bypass_from_cli_flag(false).is_none());
    }

    #[test]
    fn cli_flag_true_yields_some_with_correct_purpose() {
        let guard = sandbox_bypass_from_cli_flag(true).unwrap();
        assert_eq!(guard.purpose(), SandboxBypassPurpose::CliExplicitOptIn);
    }

    #[test]
    fn guard_purposes_round_trip_as_str() {
        assert_eq!(
            SandboxBypassPurpose::CliExplicitOptIn.as_str(),
            "cli_explicit_opt_in"
        );
        assert_eq!(
            SandboxBypassPurpose::InheritedFromParent.as_str(),
            "inherited_from_parent"
        );
        assert_eq!(SandboxBypassPurpose::Test.as_str(), "test");
    }

    #[test]
    fn missing_backend_and_unsupported_platform_return_error_instead_of_exiting() {
        let config = crate::config::SandboxConfig::default();

        let err = match create_sandbox_with_status(
            &config,
            None,
            SandboxBackendStatus::MissingBackend("bwrap"),
        ) {
            Ok(_) => panic!("missing bwrap must return Err"),
            Err(e) => e,
        };
        assert!(err.to_string().contains("bwrap"), "{err}");

        let err = match create_sandbox_with_status(
            &config,
            None,
            SandboxBackendStatus::UnsupportedPlatform,
        ) {
            Ok(_) => panic!("unsupported platform must return Err"),
            Err(e) => e,
        };
        assert!(err.to_string().contains("unsupported"), "{err}");
    }

    #[cfg(feature = "cedar")]
    #[test]
    fn cedar_enforce_load_failure_returns_error_instead_of_exiting() {
        let config = crate::config::SandboxConfig {
            cedar: Some(crate::config::CedarConfig {
                mode: crate::config::CedarMode::Enforce,
                policy_file: Some(std::path::PathBuf::from("/nonexistent/dyson-policy.cedar")),
            }),
            ..Default::default()
        };
        let err = match create_sandbox(&config, Some(SandboxBypassGuard::for_test())) {
            Ok(_) => panic!("broken enforce cedar policy must return Err"),
            Err(e) => e,
        };
        assert!(err.to_string().contains("cedar"), "{err}");
    }

    #[tokio::test]
    async fn public_sandbox_enforces_policy_without_os_backend() {
        let config = crate::config::SandboxConfig::default();
        let sandbox = create_public_sandbox(&config).unwrap();
        assert!(
            sandbox.sandbox_bypass().is_none(),
            "public sandbox must never enable sandbox_bypass"
        );
        let ctx = crate::tool::ToolContext::new(std::path::PathBuf::from("/tmp"));
        // Shell and script execution are always denied.
        let bash_dec = sandbox
            .check("bash", &serde_json::json!({"command": "id"}), &ctx)
            .await
            .unwrap();
        assert!(matches!(bash_dec, SandboxDecision::Deny { .. }), "{bash_dec:?}");
        let script_dec = sandbox
            .check_skill_script("id", std::path::Path::new("/tmp"), &ctx)
            .await
            .unwrap();
        assert!(
            matches!(script_dec, SandboxDecision::Deny { .. }),
            "{script_dec:?}"
        );
        // SSRF protection on web_fetch stays enforced.
        let ssrf_dec = sandbox
            .check(
                "web_fetch",
                &serde_json::json!({"url": "http://127.0.0.1/"}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(matches!(ssrf_dec, SandboxDecision::Deny { .. }), "{ssrf_dec:?}");
    }
}

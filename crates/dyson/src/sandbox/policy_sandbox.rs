// ===========================================================================
// PolicySandbox — enforce per-tool sandbox policies.
//
// LEARNING OVERVIEW
//
// What this file does:
//   Implements a Sandbox that enforces per-tool capability policies at
//   two levels:
//
//   1. Application-level: For Rust-native tools (read_file, write_file,
//      web_search, etc.), inspect the tool's input JSON and deny calls
//      that violate the policy.  This is possible because we know the
//      input schema for each built-in tool.
//
//   2. OS-level: For bash, translate the policy into bwrap flags (Linux)
//      or Apple Container invocations (macOS).
//
// Why two layers?
//
//   Rust-native tools are our code — the LLM can't bypass the check()
//   gate, so application-level enforcement is sufficient.  Bash is
//   different: the LLM controls an arbitrary command string that runs
//   in a shell, so we need kernel-level enforcement to prevent breakout.
//
// How check() dispatches:
//
//   1. Look up the policy for the tool (exact → glob → default)
//   2. For file tools: extract the path from input, validate against policy
//   3. For network tools: check if network capability is granted
//   4. For bash: generate bwrap/container wrapper command
//   5. For workspace/memory tools: always allow (internal tools)
//
// The after() method truncates oversized tool output to protect the
// context window.
// ===========================================================================

use std::collections::HashMap;
use std::fmt::Write;
use std::path::{Path, PathBuf};

use async_trait::async_trait;

#[cfg(target_os = "linux")]
use crate::sandbox::os::build_bwrap_command_from_policy;
#[cfg(target_os = "macos")]
use crate::sandbox::os::build_container_command_from_policy;
use crate::sandbox::policy::{Access, PathAccess, PolicyTable, SandboxPolicy, ToolPolicyConfig};
use crate::sandbox::{Sandbox, SandboxDecision};
use crate::tool::{ToolContext, ToolOutput};
use dyson_core::error::Result;

use super::MAX_OUTPUT_CHARS;

// ---------------------------------------------------------------------------
// PolicySandbox
// ---------------------------------------------------------------------------

/// Sandbox that enforces per-tool capability policies.
///
/// Combines application-level checks (for Rust-native tools) with
/// OS-level sandboxing (for bash via bwrap on Linux or Apple Containers
/// on macOS).
pub struct PolicySandbox {
    /// Resolved policy table (exact + glob + defaults).
    policies: PolicyTable,
    /// Working directory for path resolution and bash sandboxing.
    working_dir: PathBuf,
    /// When true, deny `bash` and skill-script execution outright instead of
    /// wrapping them with an OS backend (`bwrap` / `container`). Used for
    /// public agents in environments without an OS sandbox binary.
    deny_process_exec: bool,
}

impl PolicySandbox {
    /// Create from parsed config.
    ///
    /// Pre-canonicalizes all `RestrictTo` paths in the policy table so that
    /// `check_path_access` only needs to canonicalize the input path on each
    /// call, not the (static) allowed prefixes.
    pub fn new(tool_policies: &HashMap<String, ToolPolicyConfig>, working_dir: &Path) -> Self {
        let mut policies = PolicyTable::from_config(tool_policies, working_dir);
        policies.pre_canonicalize_paths();
        Self {
            policies,
            working_dir: working_dir.to_path_buf(),
            deny_process_exec: false,
        }
    }

    /// Create a policy-only sandbox that enforces all application-level
    /// tool/path/SSRF policies and denies all OS process execution (`bash`
    /// and skill scripts), without requiring `bwrap` or `container`.
    pub fn new_policy_only(
        tool_policies: &HashMap<String, ToolPolicyConfig>,
        working_dir: &Path,
    ) -> Self {
        let mut sandbox = Self::new(tool_policies, working_dir);
        sandbox.deny_process_exec = true;
        sandbox
    }
}

#[async_trait]
impl Sandbox for PolicySandbox {
    async fn check(
        &self,
        tool_name: &str,
        input: &serde_json::Value,
        _ctx: &ToolContext,
    ) -> Result<SandboxDecision> {
        let policy = self.policies.get(tool_name);

        match tool_name {
            // ----- Bash: OS-level enforcement -----
            "bash" => {
                if self.deny_process_exec {
                    return Ok(SandboxDecision::Deny {
                        reason: "bash denied: policy-only sandbox has no OS isolation backend"
                            .into(),
                    });
                }
                check_bash(input, &policy, &self.working_dir)
            }

            // ----- File read tools -----
            "read_file" | "list_files" | "search_files" | "send_file" => {
                check_file_access(tool_name, input, &policy, &self.working_dir, true, false)
            }

            // ----- File write tools -----
            "write_file" => {
                check_file_access(tool_name, input, &policy, &self.working_dir, false, true)
            }

            // ----- File read + write tools -----
            "edit_file" => {
                check_file_access(tool_name, input, &policy, &self.working_dir, true, true)
            }

            // ----- Web tools -----
            // web_search: queries a search API (no arbitrary URLs) — network gate only.
            // web_fetch: fetches arbitrary URLs — network gate + SSRF check.
            "web_search" => check_network_only(tool_name, &policy, input),
            "web_fetch" => check_web_fetch(input, &policy),

            // ----- Path-taking analysis / edit tools -----
            // These resolve their paths through `ctx.resolve_path` too;
            // the explicit arms make an operator's file_read/file_write
            // policy (including `deny`) apply to them instead of falling
            // through to the network-only default below.
            "bulk_edit" => check_named_paths(
                tool_name,
                input,
                &policy,
                &self.working_dir,
                &["path"],
                true,
                true,
            ),
            "ast_describe" | "ast_query" | "attack_surface_analyzer" => check_named_paths(
                tool_name,
                input,
                &policy,
                &self.working_dir,
                &["path"],
                true,
                false,
            ),
            "taint_trace" => check_named_paths(
                tool_name,
                input,
                &policy,
                &self.working_dir,
                &["/source/file", "/sink/file"],
                true,
                false,
            ),
            // dependency_scan reads a manifest and queries OSV.
            "dependency_scan" => {
                if let decision @ SandboxDecision::Deny { .. } =
                    check_network_only(tool_name, &policy, input)?
                {
                    return Ok(decision);
                }
                check_named_paths(
                    tool_name,
                    input,
                    &policy,
                    &self.working_dir,
                    &["path"],
                    true,
                    false,
                )
            }
            // image_generate calls the image provider and writes only to
            // a Dyson-chosen temp file.
            "image_generate" => check_network_only(tool_name, &policy, input),

            // ----- Internal tools — always allowed -----
            // skill_create writes into the workspace's skills directory,
            // the same internal store `workspace` edits.
            "workspace" | "memory_search" | "skill_create" => Ok(SandboxDecision::Allow {
                input: input.clone(),
            }),

            // ----- Network tools + unknown tools (including MCP) -----
            _ => {
                if policy.network == Access::Deny {
                    tracing::warn!(tool = tool_name, "sandbox DENY: network access blocked");
                    return Ok(SandboxDecision::Deny {
                        reason: format!(
                            "sandbox policy denies network access for tool '{tool_name}'"
                        ),
                    });
                }
                Ok(SandboxDecision::Allow {
                    input: input.clone(),
                })
            }
        }
    }

    /// A script skill runs under the `bash` policy and the same OS
    /// wrapper as a `bash` call.  The only widening is read-only access to
    /// the skill's own directory, without which the script could not load.
    async fn check_skill_script(
        &self,
        command: &str,
        skill_dir: &Path,
        _ctx: &ToolContext,
    ) -> Result<SandboxDecision> {
        if self.deny_process_exec {
            return Ok(SandboxDecision::Deny {
                reason:
                    "script skill execution denied: policy-only sandbox has no OS isolation backend"
                        .into(),
            });
        }
        let policy = skill_script_policy(self.policies.get("bash"), skill_dir);
        check_bash(
            &serde_json::json!({ "command": command }),
            &policy,
            &self.working_dir,
        )
    }

    async fn after(
        &self,
        tool_name: &str,
        _input: &serde_json::Value,
        output: &mut ToolOutput,
    ) -> Result<()> {
        // Truncate oversized output to protect the LLM context window.
        if output.content.len() > MAX_OUTPUT_CHARS {
            let original_len = output.content.len();
            // The cap is in bytes; slicing at it directly panics (and,
            // with `panic = "abort"`, kills the process) whenever a
            // multi-byte character straddles the boundary.
            let cap = output.content.floor_char_boundary(MAX_OUTPUT_CHARS);
            let truncate_at = output.content[..cap].rfind('\n').unwrap_or(cap);

            output.content.truncate(truncate_at);
            write!(
                &mut output.content,
                "\n\n[output truncated by sandbox: {original_len} chars → {truncate_at} chars]"
            )
            .unwrap();

            tracing::warn!(
                tool = tool_name,
                original_len,
                truncated_to = truncate_at,
                "tool output truncated by sandbox"
            );
        }

        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Per-tool check functions
// ---------------------------------------------------------------------------

/// Redact common secret patterns from a command string before logging.
///
/// Replaces Bearer tokens, Authorization headers, and environment variable
/// assignments that look like secrets (names containing KEY, TOKEN, SECRET,
/// PASSWORD, or CREDENTIAL) with `[REDACTED]`.
pub(crate) fn redact_secrets(command: &str) -> String {
    use regex::Regex;
    use std::sync::LazyLock;

    static BEARER_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)(Bearer\s+)\S+").unwrap());
    static AUTH_HEADER_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"(?i)(-H\s+['"]?Authorization:\s*)[^'"}\s]+"#).unwrap());
    static ENV_SECRET_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)\b(\w*(?:KEY|TOKEN|SECRET|PASSWORD|CREDENTIAL)\w*=)\S+").unwrap()
    });

    let s = BEARER_RE.replace_all(command, "${1}[REDACTED]");
    let s = AUTH_HEADER_RE.replace_all(&s, "${1}[REDACTED]");
    let s = ENV_SECRET_RE.replace_all(&s, "${1}[REDACTED]");
    s.into_owned()
}

/// The `bash` policy plus read-only access to a script skill's directory.
fn skill_script_policy(mut policy: SandboxPolicy, skill_dir: &Path) -> SandboxPolicy {
    let skill_dir = resolve_canonical(skill_dir);
    match &mut policy.file_read {
        PathAccess::Allow => {}
        PathAccess::RestrictTo(paths) => paths.push(skill_dir),
        PathAccess::Deny => policy.file_read = PathAccess::RestrictTo(vec![skill_dir]),
    }
    policy
}

/// Check bash: generate OS-level sandbox wrapper from policy.
///
/// NOTE: `network: Deny` for bash is enforced at the OS level only (bwrap
/// `--unshare-net` on Linux, network entitlement on macOS).  The
/// application-level check here does not inspect the arbitrary command string.
/// On platforms without an OS sandbox, bash is denied unless the process was
/// started with `--dangerous-no-sandbox` and bypassed `PolicySandbox` entirely.
fn check_bash(
    input: &serde_json::Value,
    policy: &SandboxPolicy,
    working_dir: &Path,
) -> Result<SandboxDecision> {
    let command = match input["command"].as_str() {
        Some(cmd) if !cmd.is_empty() => cmd,
        _ => {
            return Ok(SandboxDecision::Deny {
                reason: "missing or empty 'command' field".into(),
            });
        }
    };

    #[cfg(target_os = "macos")]
    {
        let sandboxed =
            build_container_command_from_policy(command, policy, &working_dir.to_string_lossy());

        tracing::debug!(
            original = %redact_secrets(command),
            "bash command wrapped in Apple Container"
        );

        Ok(SandboxDecision::Allow {
            input: serde_json::json!({ "command": sandboxed }),
        })
    }

    #[cfg(target_os = "linux")]
    {
        let sandboxed =
            build_bwrap_command_from_policy(command, policy, &working_dir.to_string_lossy());

        tracing::debug!(
            original = %redact_secrets(command),
            "bash command wrapped in OS sandbox (Linux bwrap, policy-based)"
        );

        Ok(SandboxDecision::Allow {
            input: serde_json::json!({ "command": sandboxed }),
        })
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (command, policy, working_dir);
        tracing::error!("OS sandbox not available on this platform");
        Ok(SandboxDecision::Deny {
            reason: "bash denied: OS sandbox is unsupported on this platform; restart with --dangerous-no-sandbox to opt out".into(),
        })
    }
}

/// Check a tool that accesses files — validate path against read/write policies.
///
/// `check_read` and `check_write` control which capabilities are validated.
/// This consolidates the formerly separate read, write, and read+write checks.
fn check_file_access(
    tool_name: &str,
    input: &serde_json::Value,
    policy: &SandboxPolicy,
    working_dir: &Path,
    check_read: bool,
    check_write: bool,
) -> Result<SandboxDecision> {
    let path_key = match tool_name {
        "list_files" | "search_files" => "path",
        _ => "file_path",
    };

    let file_path = match input[path_key].as_str() {
        Some(p) => p,
        None => {
            return Ok(SandboxDecision::Deny {
                reason: format!("missing '{path_key}' field in {tool_name} input"),
            });
        }
    };

    if check_read && !check_path_access(&policy.file_read, file_path, working_dir) {
        tracing::warn!(
            tool = tool_name,
            path = file_path,
            "sandbox DENY: file read blocked"
        );
        return Ok(SandboxDecision::Deny {
            reason: format!(
                "sandbox policy denies file read for '{file_path}' by tool '{tool_name}'"
            ),
        });
    }

    if check_write && !check_path_access(&policy.file_write, file_path, working_dir) {
        tracing::warn!(
            tool = tool_name,
            path = file_path,
            "sandbox DENY: file write blocked"
        );
        return Ok(SandboxDecision::Deny {
            reason: format!(
                "sandbox policy denies file write for '{file_path}' by tool '{tool_name}'"
            ),
        });
    }

    Ok(SandboxDecision::Allow {
        input: input.clone(),
    })
}

/// Check every path-valued field a tool names against the read/write
/// policy.  `keys` are JSON pointers (`/source/file`) or top-level keys
/// (`path`); a missing optional field means "the working directory".
fn check_named_paths(
    tool_name: &str,
    input: &serde_json::Value,
    policy: &SandboxPolicy,
    working_dir: &Path,
    keys: &[&str],
    check_read: bool,
    check_write: bool,
) -> Result<SandboxDecision> {
    for key in keys {
        let value = if key.starts_with('/') {
            input.pointer(key)
        } else {
            input.get(*key)
        };
        let file_path = value.and_then(serde_json::Value::as_str).unwrap_or(".");
        for (enabled, access, verb) in [
            (check_read, &policy.file_read, "read"),
            (check_write, &policy.file_write, "write"),
        ] {
            if enabled && !check_path_access(access, file_path, working_dir) {
                tracing::warn!(
                    tool = tool_name,
                    path = file_path,
                    "sandbox DENY: file {verb} blocked"
                );
                return Ok(SandboxDecision::Deny {
                    reason: format!(
                        "sandbox policy denies file {verb} for '{file_path}' by tool '{tool_name}'"
                    ),
                });
            }
        }
    }
    Ok(SandboxDecision::Allow {
        input: input.clone(),
    })
}

/// Check web_fetch: validate network policy and block internal/private URLs.
///
/// Same pattern as `check_file_access` but for URLs instead of paths.
/// Blocks requests to loopback, private, link-local, and multicast addresses
/// to prevent SSRF attacks.
fn check_web_fetch(input: &serde_json::Value, policy: &SandboxPolicy) -> Result<SandboxDecision> {
    // Network policy gate (same as the catch-all for unknown tools).
    if policy.network == Access::Deny {
        return Ok(SandboxDecision::Deny {
            reason: "sandbox policy denies network access for tool 'web_fetch'".into(),
        });
    }

    // SSRF check: block internal/private network URLs.
    if let Some(url) = input["url"].as_str()
        && let Err(reason) = check_url_not_internal(url)
    {
        return Ok(SandboxDecision::Deny { reason });
    }

    Ok(SandboxDecision::Allow {
        input: input.clone(),
    })
}

/// Check a tool that only needs network access — no SSRF or file checks.
fn check_network_only(
    tool_name: &str,
    policy: &SandboxPolicy,
    input: &serde_json::Value,
) -> Result<SandboxDecision> {
    if policy.network == Access::Deny {
        return Ok(SandboxDecision::Deny {
            reason: format!("sandbox policy denies network access for tool '{tool_name}'"),
        });
    }
    Ok(SandboxDecision::Allow {
        input: input.clone(),
    })
}

/// Validate that a URL does not target internal network resources.
///
/// Delegates to the shared SSRF predicates in [`crate::http`] so the
/// sandbox and the HTTP client agree on exactly which ranges are
/// considered internal (loopback, RFC1918, RFC 6598 CGNAT, link-local,
/// ULA, multicast, unspecified, and well-known cloud-metadata hosts).
///
/// Hostnames are resolved via `std::net::ToSocketAddrs` so this can be
/// called from synchronous sandbox code; every returned address is
/// checked, and DNS failures fall through (reqwest will surface the
/// underlying error later).
fn check_url_not_internal(url: &str) -> std::result::Result<(), String> {
    if !url.contains("://") {
        return Err("web_fetch blocked: URL has no scheme".to_string());
    }
    // Shared URL→host parser: strips scheme/userinfo/path/port and unwraps
    // IPv6 brackets so the sandbox and config loader agree on the host.
    let host = crate::http::host_from_url(url)
        .ok_or_else(|| "web_fetch blocked: empty host in URL".to_string())?;

    let host_lower = host.to_lowercase();
    if crate::http::is_metadata_host(host)
        || host_lower.ends_with(".internal")
        || host_lower.ends_with(".localhost")
    {
        return Err(format!(
            "web_fetch blocked: hostname '{host}' resolves to internal network"
        ));
    }

    // Try to parse as IP address directly.
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return check_ip_not_internal(ip, host);
    }

    // Hostname — resolve to IP addresses and check each one.
    // This catches DNS entries pointing to internal IPs.
    let socket_addr = format!("{host}:80");
    match std::net::ToSocketAddrs::to_socket_addrs(&socket_addr.as_str()) {
        Ok(addrs) => {
            for addr in addrs {
                check_ip_not_internal(addr.ip(), host)?;
            }
        }
        Err(_) => {
            // DNS resolution failed — allow the request through.
            // The actual HTTP client will fail with a more specific error.
            // Blocking here would be overly restrictive for legitimate hosts
            // that are temporarily unreachable.
        }
    }

    Ok(())
}

/// Check if an IP address is internal/private/reserved.  Uses the
/// shared predicates from [`crate::http`] so sandbox and HTTP-client
/// SSRF policy never diverge (in particular, CGNAT 100.64.0.0/10 is
/// rejected by both).
fn check_ip_not_internal(
    ip: std::net::IpAddr,
    original_host: &str,
) -> std::result::Result<(), String> {
    let is_internal = match ip {
        std::net::IpAddr::V4(v4) => crate::http::is_private_v4(v4),
        std::net::IpAddr::V6(v6) => crate::http::is_private_v6(v6),
    };

    if is_internal {
        Err(format!(
            "web_fetch blocked: '{original_host}' resolves to internal address {ip}"
        ))
    } else {
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Path checking helper
// ---------------------------------------------------------------------------

/// Check if a file path (from tool input) is allowed by a PathAccess policy.
///
/// Resolves the path relative to working_dir, canonicalizes to resolve
/// symlinks, and checks against the policy.  Falls back to lexical
/// normalization for paths that don't exist yet.
fn check_path_access(access: &PathAccess, file_path: &str, working_dir: &Path) -> bool {
    match access {
        PathAccess::Allow => true,
        PathAccess::Deny => false,
        PathAccess::RestrictTo(allowed) => {
            // Resolve to absolute path.
            let resolved = if Path::new(file_path).is_absolute() {
                PathBuf::from(file_path)
            } else {
                working_dir.join(file_path)
            };

            // Canonicalize to resolve symlinks.  For paths that don't exist
            // yet, canonicalize the nearest existing ancestor and re-append
            // remaining components (same pattern as tool/mod.rs).
            let canonical = resolve_canonical(&resolved);

            // Allowed prefixes are pre-canonicalized at PolicySandbox
            // construction time, so we only need a simple starts_with check.
            allowed.iter().any(|prefix| canonical.starts_with(prefix))
        }
    }
}

/// Resolve a path to its canonical form, following symlinks.
///
/// Existing prefixes are canonicalized *before* any `..` that follows
/// them is applied (as the kernel does), so `link/..` cannot be
/// collapsed lexically to a directory the link does not point under.
/// Only the nonexistent tail is normalized lexically.
pub(crate) fn resolve_canonical(path: &Path) -> PathBuf {
    resolve_canonical_depth(path, 0)
}

/// Symlink hops followed before giving up (matches Linux `MAXSYMLINKS`).
const MAX_SYMLINK_HOPS: u32 = 40;

/// Resolve `path` component by component, the way the kernel does:
/// every existing prefix is canonicalized (following symlinks) *before*
/// a following `..` is applied, so `link/..` means "the parent of the
/// link's target", not "the directory containing the link".  Only the
/// tail that does not exist yet is normalized lexically — nothing in it
/// can be a symlink.
fn resolve_canonical_depth(path: &Path, depth: u32) -> PathBuf {
    use std::path::Component;

    // Fast path: the whole path exists — canonicalize resolves it all.
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon;
    }
    if depth > MAX_SYMLINK_HOPS {
        return normalize_path(path);
    }

    let mut cur = PathBuf::new();
    // `cur` is fully canonical while `on_disk` holds; afterwards it is a
    // canonical prefix plus a lexical, nonexistent tail.
    let mut on_disk = true;
    let mut components = path.components();
    while let Some(component) = components.next() {
        match component {
            Component::Prefix(_) | Component::RootDir => cur.push(component),
            Component::CurDir => {}
            Component::ParentDir => {
                // Safe to pop: `cur` contains no symlinks at this point.
                cur.pop();
                if !on_disk {
                    on_disk = std::fs::symlink_metadata(&cur).is_ok();
                }
            }
            Component::Normal(name) => {
                let next = cur.join(name);
                match std::fs::symlink_metadata(&next) {
                    Ok(meta) if meta.file_type().is_symlink() => {
                        if let Ok(canon) = std::fs::canonicalize(&next) {
                            cur = canon;
                        } else if let Ok(target) = std::fs::read_link(&next) {
                            // Dangling link: a write would create the target.
                            let mut rest = if target.is_absolute() {
                                target
                            } else {
                                cur.join(target)
                            };
                            rest.extend(components);
                            return resolve_canonical_depth(&rest, depth + 1);
                        } else {
                            cur = next;
                            on_disk = false;
                        }
                    }
                    Ok(_) => {
                        cur = std::fs::canonicalize(&next).unwrap_or(next);
                    }
                    Err(_) => {
                        cur = next;
                        on_disk = false;
                    }
                }
            }
        }
    }
    cur
}

/// Normalize a path by resolving `.` and `..` components without touching
/// the filesystem (unlike `canonicalize()` which requires the path to exist).
fn normalize_path(path: &Path) -> PathBuf {
    let mut components = Vec::new();
    for component in path.components() {
        match component {
            std::path::Component::ParentDir => {
                components.pop();
            }
            std::path::Component::CurDir => {}
            _ => {
                components.push(component);
            }
        }
    }
    components.iter().collect()
}

// ===========================================================================
// Tests
// ===========================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool::ToolContext;

    fn wd() -> PathBuf {
        PathBuf::from("/workspace/project")
    }

    #[test]
    fn resolve_canonical_follows_symlink_before_parent_dir() {
        // SEC-08: `wd/link/..` resolves to the *link target's* parent in
        // the kernel; lexical normalisation first collapsed it to `wd`.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let wd = root.join("wd");
        let outside = root.join("outside");
        std::fs::create_dir_all(&wd).unwrap();
        std::fs::create_dir_all(outside.join("sub")).unwrap();
        std::os::unix::fs::symlink(outside.join("sub"), wd.join("link")).unwrap();
        let resolved = resolve_canonical(&wd.join("link/../secret"));
        assert_eq!(resolved, outside.join("secret"));
        assert!(!resolved.starts_with(&wd));
        // Nonexistent tails still normalise lexically.
        assert_eq!(resolve_canonical(&wd.join("a/../b")), wd.join("b"));
    }

    fn ctx() -> ToolContext {
        ToolContext::new(wd())
    }

    fn sandbox(overrides: HashMap<String, ToolPolicyConfig>) -> PolicySandbox {
        PolicySandbox::new(&overrides, &wd())
    }

    fn sandbox_default() -> PolicySandbox {
        sandbox(HashMap::new())
    }

    // -----------------------------------------------------------------------
    // normalize_path tests
    // -----------------------------------------------------------------------

    #[test]
    fn normalize_removes_parent_dir() {
        let p = normalize_path(Path::new("/workspace/project/../secret"));
        assert_eq!(p, PathBuf::from("/workspace/secret"));
    }

    #[test]
    fn normalize_removes_cur_dir() {
        let p = normalize_path(Path::new("/workspace/./project/./file"));
        assert_eq!(p, PathBuf::from("/workspace/project/file"));
    }

    #[test]
    fn normalize_complex_traversal() {
        let p = normalize_path(Path::new("/workspace/project/sub/../../etc/passwd"));
        assert_eq!(p, PathBuf::from("/workspace/etc/passwd"));
    }

    // -----------------------------------------------------------------------
    // check_path_access tests
    // -----------------------------------------------------------------------

    #[test]
    fn path_access_allow_passes() {
        assert!(check_path_access(&PathAccess::Allow, "/anything", &wd()));
    }

    #[test]
    fn path_access_deny_blocks() {
        assert!(!check_path_access(&PathAccess::Deny, "/anything", &wd()));
    }

    #[test]
    fn path_access_restrict_allows_within() {
        let access = PathAccess::RestrictTo(vec![wd()]);
        assert!(check_path_access(&access, "file.txt", &wd()));
        assert!(check_path_access(&access, "sub/dir/file.txt", &wd()));
    }

    #[test]
    fn path_access_restrict_denies_outside() {
        let access = PathAccess::RestrictTo(vec![wd()]);
        assert!(!check_path_access(&access, "/etc/passwd", &wd()));
    }

    #[test]
    fn path_access_restrict_catches_traversal() {
        let access = PathAccess::RestrictTo(vec![wd()]);
        // ../etc/passwd resolves to /workspace/etc/passwd — outside /workspace/project
        assert!(!check_path_access(&access, "../etc/passwd", &wd()));
    }

    #[test]
    fn path_access_restrict_multiple_prefixes() {
        // Canonicalize /tmp to match what PolicySandbox::new() does in production.
        // On macOS, /tmp is a symlink to /private/tmp.
        let tmp_canonical = std::fs::canonicalize("/tmp").unwrap_or_else(|_| PathBuf::from("/tmp"));
        let access = PathAccess::RestrictTo(vec![wd(), tmp_canonical]);
        assert!(check_path_access(&access, "file.txt", &wd()));
        assert!(check_path_access(&access, "/tmp/scratch", &wd()));
        assert!(!check_path_access(&access, "/etc/passwd", &wd()));
    }

    #[test]
    fn path_access_restrict_catches_symlink() {
        // Create a symlink inside a temp dir that points outside the allowed area.
        let tmp = std::env::temp_dir().join("dyson_sandbox_symlink_test");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        let target = std::env::temp_dir().join("dyson_sandbox_symlink_target");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("secret.txt"), "secret").unwrap();

        // Create symlink: tmp/link → target (which is outside tmp)
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, tmp.join("link")).unwrap();

        let access = PathAccess::RestrictTo(vec![tmp.clone()]);
        // The symlink resolves outside the allowed directory.
        let symlink_path = tmp.join("link").join("secret.txt");
        assert!(
            !check_path_access(&access, symlink_path.to_str().unwrap(), &tmp),
            "symlink escaping allowed directory should be denied"
        );

        // Cleanup.
        let _ = std::fs::remove_dir_all(&tmp);
        let _ = std::fs::remove_dir_all(&target);
    }

    // -----------------------------------------------------------------------
    // Bash tool checks
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn bash_empty_command_denied() {
        let s = sandbox_default();
        let ctx = ctx();
        let input = serde_json::json!({"command": ""});
        let decision = s.check("bash", &input, &ctx).await.unwrap();
        assert!(matches!(decision, SandboxDecision::Deny { .. }));
    }

    #[tokio::test]
    async fn bash_missing_command_denied() {
        let s = sandbox_default();
        let ctx = ctx();
        let input = serde_json::json!({});
        let decision = s.check("bash", &input, &ctx).await.unwrap();
        assert!(matches!(decision, SandboxDecision::Deny { .. }));
    }

    #[tokio::test]
    async fn bash_valid_command_wrapped() {
        let s = sandbox_default();
        let ctx = ctx();
        let input = serde_json::json!({"command": "ls -la"});
        let decision = s.check("bash", &input, &ctx).await.unwrap();
        match decision {
            SandboxDecision::Allow { input } => {
                let cmd = input["command"].as_str().unwrap();
                assert!(cmd.contains("ls -la"));
                #[cfg(target_os = "linux")]
                assert!(cmd.contains("bwrap"));
                #[cfg(target_os = "macos")]
                assert!(cmd.contains("container run"));
            }
            other => panic!("expected Allow, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn skill_script_wrapped_like_bash() {
        // A script skill must get the OS wrapper a bash call gets, under the
        // bash policy (no network), plus a read-only mount of its own dir.
        let s = sandbox_default();
        let skill_dir = tempfile::tempdir().unwrap();
        let canonical = std::fs::canonicalize(skill_dir.path()).unwrap();
        let command = "cd '/skills/x' && exec bash '/skills/x/bin/run.sh'";
        let decision = s
            .check_skill_script(command, skill_dir.path(), &ctx())
            .await
            .unwrap();
        let SandboxDecision::Allow { input } = decision else {
            panic!("expected Allow, got: {decision:?}");
        };
        let cmd = input["command"].as_str().unwrap();
        let bash = match s
            .check("bash", &serde_json::json!({ "command": command }), &ctx())
            .await
            .unwrap()
        {
            SandboxDecision::Allow { input } => input["command"].as_str().unwrap().to_string(),
            other => panic!("expected Allow, got: {other:?}"),
        };
        assert_ne!(cmd, command, "script command must be wrapped");
        assert!(
            cmd.contains("exec bash '\\''/skills/x/bin/run.sh'\\''"),
            "{cmd}"
        );
        let dir = canonical.display();
        #[cfg(target_os = "linux")]
        {
            assert!(cmd.starts_with("bwrap "), "{cmd}");
            assert!(cmd.contains("--unshare-net"), "{cmd}");
            assert!(cmd.contains(&format!("--ro-bind '{dir}' '{dir}'")), "{cmd}");
            assert!(!bash.contains(&format!("'{dir}'")), "{bash}");
        }
        #[cfg(target_os = "macos")]
        {
            assert!(cmd.starts_with("container run"), "{cmd}");
            assert!(cmd.contains("--network none"), "{cmd}");
            assert!(cmd.contains(&format!("-v '{dir}':'{dir}':ro")), "{cmd}");
            assert!(!bash.contains(&format!("'{dir}'")), "{bash}");
        }
    }

    #[test]
    fn skill_script_policy_only_adds_skill_dir_read() {
        let dir = Path::new("/skills/x");
        let base = SandboxPolicy {
            network: Access::Deny,
            file_read: PathAccess::RestrictTo(vec![wd()]),
            file_write: PathAccess::RestrictTo(vec![wd()]),
            process_exec: Access::Allow,
        };
        let p = skill_script_policy(base.clone(), dir);
        assert_eq!(p.network, base.network);
        assert_eq!(p.file_write, base.file_write);
        assert_eq!(p.process_exec, base.process_exec);
        assert_eq!(
            p.file_read,
            PathAccess::RestrictTo(vec![wd(), resolve_canonical(dir)])
        );

        let denied = SandboxPolicy {
            file_read: PathAccess::Deny,
            ..base.clone()
        };
        assert_eq!(
            skill_script_policy(denied, dir).file_read,
            PathAccess::RestrictTo(vec![resolve_canonical(dir)])
        );

        let open = SandboxPolicy {
            file_read: PathAccess::Allow,
            ..base
        };
        assert_eq!(skill_script_policy(open, dir).file_read, PathAccess::Allow);
    }

    #[tokio::test]
    async fn skill_script_follows_bash_policy_override() {
        // A config that lets bash reach the network lets script skills too;
        // the script is never stricter or looser than bash.
        let mut overrides = HashMap::new();
        overrides.insert(
            "bash".to_string(),
            ToolPolicyConfig {
                network: Some("allow".into()),
                ..Default::default()
            },
        );
        let s = sandbox(overrides);
        let decision = s
            .check_skill_script("exec bash run.sh", Path::new("/skills/x"), &ctx())
            .await
            .unwrap();
        let SandboxDecision::Allow { input } = decision else {
            panic!("expected Allow, got: {decision:?}");
        };
        let cmd = input["command"].as_str().unwrap();
        assert!(!cmd.contains("--unshare-net"), "{cmd}");
        assert!(!cmd.contains("--network none"), "{cmd}");
    }

    // -----------------------------------------------------------------------
    // SEC-07: path-taking tools beyond the core file tools
    // -----------------------------------------------------------------------

    fn is_deny(d: &SandboxDecision) -> bool {
        matches!(d, SandboxDecision::Deny { .. })
    }

    #[tokio::test]
    async fn path_taking_tools_are_confined_to_cwd() {
        let s = sandbox_default();
        let ctx = ctx();
        for (tool, input) in [
            (
                "bulk_edit",
                serde_json::json!({"operation": "find_replace", "path": "/etc"}),
            ),
            ("dependency_scan", serde_json::json!({"path": "/etc"})),
            ("ast_describe", serde_json::json!({"path": "/etc/passwd"})),
            (
                "ast_query",
                serde_json::json!({"query": "(x)", "path": "/etc"}),
            ),
            (
                "attack_surface_analyzer",
                serde_json::json!({"path": "../../.."}),
            ),
            (
                "taint_trace",
                serde_json::json!({
                    "source": {"file": "src/a.rs", "line": 1},
                    "sink": {"file": "/etc/passwd", "line": 1}
                }),
            ),
        ] {
            let d = s.check(tool, &input, &ctx).await.unwrap();
            assert!(is_deny(&d), "{tool} escaped cwd: {d:?}");
        }
    }

    #[tokio::test]
    async fn path_taking_tools_allow_in_cwd_paths() {
        let s = sandbox_default();
        let ctx = ctx();
        for (tool, input) in [
            (
                "bulk_edit",
                serde_json::json!({"operation": "find_replace", "path": "."}),
            ),
            ("dependency_scan", serde_json::json!({"path": "Cargo.toml"})),
            (
                "ast_describe",
                serde_json::json!({"snippet": "fn x(){}", "language": "rust"}),
            ),
            ("ast_query", serde_json::json!({"query": "(x)"})),
            (
                "attack_surface_analyzer",
                serde_json::json!({"path": "src"}),
            ),
            (
                "taint_trace",
                serde_json::json!({
                    "source": {"file": "src/a.rs", "line": 1},
                    "sink": {"file": "src/b.rs", "line": 2}
                }),
            ),
            ("image_generate", serde_json::json!({"prompt": "a cat"})),
            (
                "skill_create",
                serde_json::json!({"name": "x", "description": "y"}),
            ),
        ] {
            let d = s.check(tool, &input, &ctx).await.unwrap();
            assert!(!is_deny(&d), "{tool} wrongly denied: {d:?}");
        }
    }

    #[tokio::test]
    async fn bulk_edit_honours_file_write_deny() {
        let mut overrides = HashMap::new();
        overrides.insert(
            "bulk_edit".into(),
            ToolPolicyConfig {
                file_write: Some(crate::sandbox::policy::ToolPolicyPathConfig::Simple(
                    "deny".into(),
                )),
                ..Default::default()
            },
        );
        let s = sandbox(overrides);
        let d = s
            .check(
                "bulk_edit",
                &serde_json::json!({"operation": "find_replace", "path": "."}),
                &ctx(),
            )
            .await
            .unwrap();
        assert!(is_deny(&d), "file_write deny ignored: {d:?}");
    }

    // -----------------------------------------------------------------------
    // Read file checks
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn read_file_allowed_in_cwd() {
        let s = sandbox_default();
        let ctx = ctx();
        let input = serde_json::json!({"file_path": "src/main.rs"});
        let decision = s.check("read_file", &input, &ctx).await.unwrap();
        assert!(matches!(decision, SandboxDecision::Allow { .. }));
    }

    #[tokio::test]
    async fn read_file_denied_outside_cwd() {
        let s = sandbox_default();
        let ctx = ctx();
        let input = serde_json::json!({"file_path": "/etc/passwd"});
        let decision = s.check("read_file", &input, &ctx).await.unwrap();
        match decision {
            SandboxDecision::Deny { reason } => {
                assert!(reason.contains("denies file read"));
                assert!(reason.contains("/etc/passwd"));
            }
            other => panic!("expected Deny, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn read_file_denied_traversal() {
        let s = sandbox_default();
        let ctx = ctx();
        let input = serde_json::json!({"file_path": "../../../etc/shadow"});
        let decision = s.check("read_file", &input, &ctx).await.unwrap();
        assert!(matches!(decision, SandboxDecision::Deny { .. }));
    }

    #[tokio::test]
    async fn read_file_denied_when_policy_denies() {
        let mut overrides = HashMap::new();
        overrides.insert(
            "read_file".into(),
            ToolPolicyConfig {
                file_read: Some(crate::sandbox::policy::ToolPolicyPathConfig::Simple(
                    "deny".into(),
                )),
                ..Default::default()
            },
        );
        let s = sandbox(overrides);
        let ctx = ctx();
        let input = serde_json::json!({"file_path": "src/main.rs"});
        let decision = s.check("read_file", &input, &ctx).await.unwrap();
        assert!(matches!(decision, SandboxDecision::Deny { .. }));
    }

    // -----------------------------------------------------------------------
    // Write file checks
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn write_file_allowed_in_cwd() {
        let s = sandbox_default();
        let ctx = ctx();
        let input = serde_json::json!({"file_path": "output.txt", "content": "hello"});
        let decision = s.check("write_file", &input, &ctx).await.unwrap();
        assert!(matches!(decision, SandboxDecision::Allow { .. }));
    }

    #[tokio::test]
    async fn write_file_denied_outside_cwd() {
        let s = sandbox_default();
        let ctx = ctx();
        let input = serde_json::json!({"file_path": "/etc/crontab", "content": "evil"});
        let decision = s.check("write_file", &input, &ctx).await.unwrap();
        assert!(matches!(decision, SandboxDecision::Deny { .. }));
    }

    #[tokio::test]
    async fn write_file_denied_traversal() {
        let s = sandbox_default();
        let ctx = ctx();
        let input = serde_json::json!({"file_path": "../../etc/passwd", "content": "x"});
        let decision = s.check("write_file", &input, &ctx).await.unwrap();
        assert!(matches!(decision, SandboxDecision::Deny { .. }));
    }

    // -----------------------------------------------------------------------
    // Edit file checks
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn edit_file_allowed_in_cwd() {
        let s = sandbox_default();
        let ctx = ctx();
        let input = serde_json::json!({"file_path": "src/lib.rs", "content": "updated"});
        let decision = s.check("edit_file", &input, &ctx).await.unwrap();
        assert!(matches!(decision, SandboxDecision::Allow { .. }));
    }

    #[tokio::test]
    async fn edit_file_denied_outside_cwd() {
        let s = sandbox_default();
        let ctx = ctx();
        let input = serde_json::json!({"file_path": "/root/.bashrc", "content": "evil"});
        let decision = s.check("edit_file", &input, &ctx).await.unwrap();
        assert!(matches!(decision, SandboxDecision::Deny { .. }));
    }

    // -----------------------------------------------------------------------
    // Missing path field checks
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn read_file_denied_when_path_missing() {
        let s = sandbox_default();
        let ctx = ctx();
        let input = serde_json::json!({"content": "no path here"});
        let decision = s.check("read_file", &input, &ctx).await.unwrap();
        assert!(matches!(decision, SandboxDecision::Deny { .. }));
    }

    #[tokio::test]
    async fn write_file_denied_when_path_missing() {
        let s = sandbox_default();
        let ctx = ctx();
        let input = serde_json::json!({"content": "no path here"});
        let decision = s.check("write_file", &input, &ctx).await.unwrap();
        assert!(matches!(decision, SandboxDecision::Deny { .. }));
    }

    #[tokio::test]
    async fn edit_file_denied_when_path_missing() {
        let s = sandbox_default();
        let ctx = ctx();
        let input = serde_json::json!({"content": "no path here"});
        let decision = s.check("edit_file", &input, &ctx).await.unwrap();
        assert!(matches!(decision, SandboxDecision::Deny { .. }));
    }

    // -----------------------------------------------------------------------
    // Web search checks
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn web_search_allowed_by_default() {
        let s = sandbox_default();
        let ctx = ctx();
        let input = serde_json::json!({"query": "rust async"});
        let decision = s.check("web_search", &input, &ctx).await.unwrap();
        assert!(matches!(decision, SandboxDecision::Allow { .. }));
    }

    #[tokio::test]
    async fn web_search_denied_when_network_denied() {
        let mut overrides = HashMap::new();
        overrides.insert(
            "web_search".into(),
            ToolPolicyConfig {
                network: Some("deny".into()),
                ..Default::default()
            },
        );
        let s = sandbox(overrides);
        let ctx = ctx();
        let input = serde_json::json!({"query": "test"});
        let decision = s.check("web_search", &input, &ctx).await.unwrap();
        match decision {
            SandboxDecision::Deny { reason } => {
                assert!(reason.contains("denies network"));
            }
            other => panic!("expected Deny, got: {other:?}"),
        }
    }

    // -----------------------------------------------------------------------
    // Workspace tools always allowed
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn workspace_tools_always_pass() {
        let s = sandbox_default();
        let ctx = ctx();
        for tool in &["workspace", "memory_search"] {
            let input = serde_json::json!({});
            let decision = s.check(tool, &input, &ctx).await.unwrap();
            assert!(
                matches!(decision, SandboxDecision::Allow { .. }),
                "{tool} should always be allowed"
            );
        }
    }

    // -----------------------------------------------------------------------
    // MCP / unknown tool checks
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn mcp_tool_allowed_by_default() {
        let s = sandbox_default();
        let ctx = ctx();
        let input = serde_json::json!({"query": "test"});
        let decision = s.check("mcp__github__search", &input, &ctx).await.unwrap();
        assert!(matches!(decision, SandboxDecision::Allow { .. }));
    }

    #[tokio::test]
    async fn mcp_tool_denied_when_network_denied_via_glob() {
        let mut overrides = HashMap::new();
        overrides.insert(
            "mcp__*".into(),
            ToolPolicyConfig {
                network: Some("deny".into()),
                ..Default::default()
            },
        );
        let s = sandbox(overrides);
        let ctx = ctx();
        let input = serde_json::json!({});
        let decision = s.check("mcp__github__search", &input, &ctx).await.unwrap();
        assert!(matches!(decision, SandboxDecision::Deny { .. }));
    }

    #[tokio::test]
    async fn mcp_specific_glob_overrides_broad() {
        let mut overrides = HashMap::new();
        overrides.insert(
            "mcp__*".into(),
            ToolPolicyConfig {
                network: Some("deny".into()),
                ..Default::default()
            },
        );
        overrides.insert(
            "mcp__github__*".into(),
            ToolPolicyConfig {
                network: Some("allow".into()),
                ..Default::default()
            },
        );
        let s = sandbox(overrides);
        let ctx = ctx();

        // github MCP tool should be allowed (specific glob).
        let decision = s
            .check("mcp__github__search", &serde_json::json!({}), &ctx)
            .await
            .unwrap();
        assert!(matches!(decision, SandboxDecision::Allow { .. }));

        // Other MCP tool should be denied (broad glob).
        let decision = s
            .check("mcp__slack__post", &serde_json::json!({}), &ctx)
            .await
            .unwrap();
        assert!(matches!(decision, SandboxDecision::Deny { .. }));
    }

    // -----------------------------------------------------------------------
    // after() output truncation
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn after_truncates_oversized_output() {
        let s = sandbox_default();
        let input = serde_json::json!({});
        let big = "a".repeat(1000) + "\n";
        let content = big.repeat(200); // 200K+ chars
        let original_len = content.len();
        let mut output = ToolOutput::success(content);

        s.after("some_tool", &input, &mut output).await.unwrap();
        assert!(output.content.len() < original_len);
        assert!(output.content.contains("[output truncated by sandbox"));
    }

    #[tokio::test]
    async fn after_truncates_on_a_char_boundary_without_newlines() {
        // A 4-byte character occupying bytes 99_998..100_002 straddles the
        // cap, and with no newline before it the cut lands on the cap
        // itself.  Slicing there used to panic, which aborts the release
        // build.
        let s = sandbox_default();
        let input = serde_json::json!({});
        let content = "a".repeat(MAX_OUTPUT_CHARS - 2) + "\u{1F600}" + &"b".repeat(10);
        assert!(!content.is_char_boundary(MAX_OUTPUT_CHARS));
        let mut output = ToolOutput::success(content);

        s.after("some_tool", &input, &mut output).await.unwrap();
        assert!(
            output
                .content
                .starts_with(&"a".repeat(MAX_OUTPUT_CHARS - 2))
        );
        assert!(!output.content.contains('\u{1F600}'));
        assert!(output.content.contains("[output truncated by sandbox"));
    }

    #[tokio::test]
    async fn after_does_not_truncate_small_output() {
        let s = sandbox_default();
        let input = serde_json::json!({});
        let mut output = ToolOutput::success("small result".to_string());

        s.after("bash", &input, &mut output).await.unwrap();
        assert_eq!(output.content, "small result");
    }

    // -----------------------------------------------------------------------
    // list_files and search_files use "path" key
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn list_files_uses_path_key() {
        let s = sandbox_default();
        let ctx = ctx();
        let input = serde_json::json!({"path": "/etc"});
        let decision = s.check("list_files", &input, &ctx).await.unwrap();
        assert!(matches!(decision, SandboxDecision::Deny { .. }));
    }

    #[tokio::test]
    async fn list_files_allowed_in_cwd() {
        let s = sandbox_default();
        let ctx = ctx();
        let input = serde_json::json!({"path": "src"});
        let decision = s.check("list_files", &input, &ctx).await.unwrap();
        assert!(matches!(decision, SandboxDecision::Allow { .. }));
    }

    #[tokio::test]
    async fn search_files_denied_outside_cwd() {
        let s = sandbox_default();
        let ctx = ctx();
        let input = serde_json::json!({"path": "/var/log"});
        let decision = s.check("search_files", &input, &ctx).await.unwrap();
        assert!(matches!(decision, SandboxDecision::Deny { .. }));
    }

    // -----------------------------------------------------------------------
    // Custom policy with restrict_to paths
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn custom_write_restriction() {
        let mut overrides = HashMap::new();
        overrides.insert(
            "write_file".into(),
            ToolPolicyConfig {
                file_write: Some(crate::sandbox::policy::ToolPolicyPathConfig::RestrictTo(
                    vec!["/tmp/output".into()],
                )),
                ..Default::default()
            },
        );
        let s = sandbox(overrides);
        let ctx = ctx();

        // Allowed in /tmp/output.
        let input = serde_json::json!({"file_path": "/tmp/output/result.txt", "content": "ok"});
        let decision = s.check("write_file", &input, &ctx).await.unwrap();
        assert!(matches!(decision, SandboxDecision::Allow { .. }));

        // Denied in working directory (overridden away).
        let input = serde_json::json!({"file_path": "local.txt", "content": "nope"});
        let decision = s.check("write_file", &input, &ctx).await.unwrap();
        assert!(matches!(decision, SandboxDecision::Deny { .. }));
    }

    // -----------------------------------------------------------------------
    // web_fetch SSRF checks
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn web_fetch_allows_public_url() {
        let s = sandbox_default();
        let ctx = ctx();
        let input = serde_json::json!({"url": "https://example.com/page"});
        let decision = s.check("web_fetch", &input, &ctx).await.unwrap();
        assert!(matches!(decision, SandboxDecision::Allow { .. }));
    }

    #[tokio::test]
    async fn web_fetch_blocks_localhost() {
        let s = sandbox_default();
        let ctx = ctx();
        let input = serde_json::json!({"url": "http://localhost:8080/admin"});
        let decision = s.check("web_fetch", &input, &ctx).await.unwrap();
        assert!(matches!(decision, SandboxDecision::Deny { .. }));
    }

    #[tokio::test]
    async fn web_fetch_blocks_127_0_0_1() {
        let s = sandbox_default();
        let ctx = ctx();
        let input = serde_json::json!({"url": "http://127.0.0.1:9200/_cat/indices"});
        let decision = s.check("web_fetch", &input, &ctx).await.unwrap();
        match decision {
            SandboxDecision::Deny { reason } => {
                assert!(reason.contains("internal address"));
            }
            other => panic!("expected Deny, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn web_fetch_blocks_loopback_behind_a_fake_userinfo() {
        // reqwest connects to 127.0.0.1 for each of these; the old
        // host parser split on `/` only and judged `example.com`.
        let s = sandbox_default();
        let ctx = ctx();
        for url in [
            "http://127.0.0.1?@example.com",
            "http://127.0.0.1#@example.com",
            "http://127.0.0.1\\@example.com/",
        ] {
            let input = serde_json::json!({ "url": url });
            match s.check("web_fetch", &input, &ctx).await.unwrap() {
                SandboxDecision::Deny { reason } => {
                    assert!(reason.contains("127.0.0.1"), "{url}: {reason}");
                }
                other => panic!("{url}: expected Deny, got: {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn web_fetch_blocks_private_10() {
        let s = sandbox_default();
        let ctx = ctx();
        let input = serde_json::json!({"url": "http://10.0.0.1/internal"});
        let decision = s.check("web_fetch", &input, &ctx).await.unwrap();
        assert!(matches!(decision, SandboxDecision::Deny { .. }));
    }

    #[tokio::test]
    async fn web_fetch_blocks_private_172() {
        let s = sandbox_default();
        let ctx = ctx();
        let input = serde_json::json!({"url": "http://172.16.0.1:3000/"});
        let decision = s.check("web_fetch", &input, &ctx).await.unwrap();
        assert!(matches!(decision, SandboxDecision::Deny { .. }));
    }

    #[tokio::test]
    async fn web_fetch_blocks_private_192() {
        let s = sandbox_default();
        let ctx = ctx();
        let input = serde_json::json!({"url": "http://192.168.1.1/"});
        let decision = s.check("web_fetch", &input, &ctx).await.unwrap();
        assert!(matches!(decision, SandboxDecision::Deny { .. }));
    }

    #[tokio::test]
    async fn web_fetch_blocks_metadata_endpoint() {
        let s = sandbox_default();
        let ctx = ctx();
        let input = serde_json::json!({"url": "http://169.254.169.254/latest/meta-data/"});
        let decision = s.check("web_fetch", &input, &ctx).await.unwrap();
        match decision {
            SandboxDecision::Deny { reason } => {
                assert!(reason.contains("169.254.169.254"));
            }
            other => panic!("expected Deny, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn web_fetch_blocks_ipv6_loopback() {
        let s = sandbox_default();
        let ctx = ctx();
        let input = serde_json::json!({"url": "http://[::1]:8080/"});
        let decision = s.check("web_fetch", &input, &ctx).await.unwrap();
        assert!(matches!(decision, SandboxDecision::Deny { .. }));
    }

    #[tokio::test]
    async fn web_fetch_blocks_zero_addr() {
        let s = sandbox_default();
        let ctx = ctx();
        let input = serde_json::json!({"url": "http://0.0.0.0/"});
        let decision = s.check("web_fetch", &input, &ctx).await.unwrap();
        assert!(matches!(decision, SandboxDecision::Deny { .. }));
    }

    #[tokio::test]
    async fn web_fetch_denied_when_network_denied() {
        let mut overrides = HashMap::new();
        overrides.insert(
            "web_fetch".into(),
            ToolPolicyConfig {
                network: Some("deny".into()),
                ..Default::default()
            },
        );
        let s = sandbox(overrides);
        let ctx = ctx();
        let input = serde_json::json!({"url": "https://example.com"});
        let decision = s.check("web_fetch", &input, &ctx).await.unwrap();
        assert!(matches!(decision, SandboxDecision::Deny { .. }));
    }

    // -----------------------------------------------------------------------
    // check_url_not_internal unit tests
    // -----------------------------------------------------------------------

    #[test]
    fn ssrf_allows_public_ip() {
        assert!(check_url_not_internal("https://93.184.216.34/page").is_ok());
    }

    #[test]
    fn ssrf_blocks_localhost_hostname() {
        assert!(check_url_not_internal("http://localhost/").is_err());
    }

    #[test]
    fn ssrf_blocks_dot_localhost() {
        assert!(check_url_not_internal("http://evil.localhost/").is_err());
    }

    #[test]
    fn ssrf_blocks_dot_internal() {
        assert!(check_url_not_internal("http://metadata.google.internal/").is_err());
    }

    #[test]
    fn ssrf_blocks_127_x() {
        assert!(check_url_not_internal("http://127.0.0.1/").is_err());
        assert!(check_url_not_internal("http://127.255.255.255/").is_err());
    }

    #[test]
    fn ssrf_blocks_private_ranges() {
        assert!(check_url_not_internal("http://10.0.0.1/").is_err());
        assert!(check_url_not_internal("http://172.16.0.1/").is_err());
        assert!(check_url_not_internal("http://172.31.255.255/").is_err());
        assert!(check_url_not_internal("http://192.168.0.1/").is_err());
    }

    #[test]
    fn ssrf_allows_172_outside_private() {
        // 172.32.0.1 is NOT in the 172.16.0.0/12 range — should be allowed.
        assert!(check_url_not_internal("http://172.32.0.1/").is_ok());
    }

    #[test]
    fn ssrf_blocks_link_local() {
        assert!(check_url_not_internal("http://169.254.169.254/").is_err());
        assert!(check_url_not_internal("http://169.254.0.1/").is_err());
    }

    #[test]
    fn ssrf_blocks_cgnat_rfc6598() {
        // 100.64.0.0/10 is RFC 6598 shared CGNAT space.  The consolidated
        // SSRF path must refuse it — previously only the HTTP client did.
        assert!(check_url_not_internal("http://100.64.0.1/").is_err());
        assert!(check_url_not_internal("http://100.127.255.255/").is_err());
    }

    #[test]
    fn ssrf_allows_100_outside_cgnat() {
        // 100.0.0.1 is outside 100.64.0.0/10 — should be allowed.
        assert!(check_url_not_internal("http://100.0.0.1/").is_ok());
    }

    #[test]
    fn ssrf_blocks_multicast() {
        assert!(check_url_not_internal("http://224.0.0.1/").is_err());
        assert!(check_url_not_internal("http://239.255.255.255/").is_err());
    }

    #[test]
    fn ssrf_blocks_ipv6_loopback() {
        assert!(check_url_not_internal("http://[::1]/").is_err());
    }

    #[test]
    fn ssrf_blocks_ipv6_link_local() {
        assert!(check_url_not_internal("http://[fe80::1]/").is_err());
    }

    #[test]
    fn ssrf_blocks_ipv6_ula() {
        assert!(check_url_not_internal("http://[fd12::1]/").is_err());
    }

    #[test]
    fn ssrf_handles_url_with_port() {
        assert!(check_url_not_internal("http://127.0.0.1:8080/").is_err());
        assert!(check_url_not_internal("https://example.com:443/").is_ok());
    }

    #[test]
    fn ssrf_handles_url_with_userinfo() {
        assert!(check_url_not_internal("http://user:pass@127.0.0.1/").is_err());
        assert!(check_url_not_internal("http://user@example.com/").is_ok());
    }

    #[test]
    fn ssrf_rejects_no_scheme() {
        assert!(check_url_not_internal("127.0.0.1/path").is_err());
    }

    #[test]
    fn ssrf_handles_empty_host() {
        assert!(check_url_not_internal("http:///path").is_err());
    }
}

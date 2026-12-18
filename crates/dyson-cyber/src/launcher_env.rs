//! Root-only launcher configuration files and explicit child environment
//! construction.
//!
//! Because launchers are now children of the `dyson` process (which holds
//! `SWARM_BEARER_TOKEN`, `configure_secret_hash`, `state_sync_token`, etc.
//! in memory and/or environment), every child process spawned by the run
//! manager or harness checks starts from `Command::env_clear()` with an
//! explicit allowlist of non-secret OS/TLS variables.
//!
//! Swarm inference credentials and projected HTTP MCP servers are written
//! atomically to root-only (`0600`) files under `/run/glitch/`:
//!
//! - `/run/glitch/launcher.env`: `SWARM_CYBER='1'`, `SWARM_PROXY_URL`
//!   pointing at the loopback identity forwarder (`http://127.0.0.1:6081/llm`),
//!   `SWARM_PROXY_TOKEN` (when configured), and optional `SWARM_INSTANCE_ID`.
//!   Never contains `SWARM_BEARER_TOKEN`, the configure secret, or state-sync
//!   / ingest tokens.
//! - `/run/glitch/mcp-servers.json`: `{"mcpServers": { "<name>": { "url", "headers" } }}`
//!   containing only HTTP MCP servers, with Swarm `/mcp/` URLs rewritten onto
//!   the loopback identity forwarder so Strix and Mantis automatically send
//!   the pod's workload identity token.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::process::Command;

use dyson_common::contracts::ENV_CYBER;
use serde_json::{Map, Value, json};
use url::Url;

/// Default root-only env file written for Python launchers.
pub const DEFAULT_LAUNCHER_ENV: &str = "/run/glitch/launcher.env";
/// Default root-only Swarm HTTP MCP server file written for Strix & Mantis.
pub const DEFAULT_MCP_CONFIG: &str = "/run/glitch/mcp-servers.json";
/// Default loopback bind address for the in-process workload-identity forwarder.
pub const DEFAULT_FORWARDER_BIND: &str = "127.0.0.1:6081";
/// Default `PATH` when the parent process has none.
const DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
/// Default `HOME` when the parent process has none.
const DEFAULT_HOME: &str = "/root";
/// Default herdr configuration path installed in the Cyber Dyson image.
const DEFAULT_HERDR_CONFIG: &str = "/usr/local/lib/dyson/glitch-herdr.toml";

/// Env var telling launchers where Dyson wrote the launcher env file.
pub const ENV_LAUNCHER_ENV: &str = "DYSON_LAUNCHER_ENV";
/// Env var telling launchers where Dyson wrote the projected Swarm MCP file.
pub const ENV_MCP_CONFIG: &str = "DYSON_MCP_CONFIG";

/// Non-secret OS, TLS and tool cache variables copied from `dyson`'s ambient
/// environment to launcher children. Everything else (including every
/// `SWARM_*`, `DYSON_*`, provider API key, or bearer secret) is stripped via
/// `Command::env_clear()`.
const LAUNCHER_ENV_PASS: &[&str] = &[
    "PATH",
    "HOME",
    "LANG",
    "LC_ALL",
    "TZ",
    "TMPDIR",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "REQUESTS_CA_BUNDLE",
    "CURL_CA_BUNDLE",
    "GIT_SSL_CAINFO",
    "GIT_SSL_CAPATH",
    "GLITCH_CACHE_DIR",
    "GLITCH_SOURCESCAN_SERIAL",
    "OPENHACK_TELEMETRY",
    "OPENHACK_NO_UPDATE_CHECK",
    "DOCKER_HOST",
];

/// Non-secret variables copied to `git ls-remote` subprocesses.
const GIT_ENV_PASS: &[&str] = &[
    "PATH",
    "HOME",
    "LANG",
    "LC_ALL",
    "TZ",
    "TMPDIR",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "GIT_SSL_CAINFO",
    "GIT_SSL_CAPATH",
    "CURL_CA_BUNDLE",
    "HTTPS_PROXY",
    "https_proxy",
    "HTTP_PROXY",
    "http_proxy",
    "NO_PROXY",
    "no_proxy",
];

/// Non-secret variables copied to interactive `herdr` / login shell terminals.
const TERMINAL_ENV_PASS: &[&str] = &[
    "PATH",
    "HOME",
    "LANG",
    "LC_ALL",
    "TZ",
    "TMPDIR",
    "USER",
    "LOGNAME",
    "HERDR_CONFIG_PATH",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "CURL_CA_BUNDLE",
    "OPENHACK_TELEMETRY",
    "OPENHACK_NO_UPDATE_CHECK",
    "DOCKER_HOST",
];

/// Contents of `/run/glitch/launcher.env`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LauncherEnvConfig {
    /// Loopback forwarder URL, e.g. `http://127.0.0.1:6081/llm`.
    pub proxy_url: String,
    /// Instance proxy token (`pt_...`) for Swarm's `/llm` door; never the
    /// instance HTTP bearer or configure secret.
    pub proxy_token: Option<String>,
    /// Optional non-secret Swarm instance identifier.
    pub instance_id: Option<String>,
}

/// Normalize Swarm's LLM proxy base URL to the `/llm` prefix expected by
/// `dyson-identity-forwarder`.
///
/// Dyson's `/api/admin/configure` carries `proxy_base` as
/// `https://<swarm>/llm/openrouter` (whereas boot `SWARM_PROXY_URL` is
/// `https://<swarm>/llm`). Stripping `/openrouter[/v1]` yields the `/llm`
/// base so the forwarder allows both `/llm/...` and sibling `/mcp/...`.
pub fn normalize_swarm_llm_upstream(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    let without_v1 = trimmed
        .strip_suffix("/openrouter/v1")
        .or_else(|| trimmed.strip_suffix("/openrouter"))
        .unwrap_or(trimmed);
    let url = Url::parse(without_v1).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    Some(without_v1.to_owned())
}

/// The `/llm` URL served by a loopback forwarder bound at `bind_addr`.
pub fn forwarder_llm_url(bind_addr: &str) -> String {
    format!("http://{}/llm", bind_addr.trim_end_matches('/'))
}

/// The `http://<bind_addr>` origin served by a loopback forwarder.
pub fn forwarder_origin(bind_addr: &str) -> String {
    format!("http://{}", bind_addr.trim_end_matches('/'))
}

fn single_quote(value: &str) -> io::Result<String> {
    if value.contains(['\n', '\r', '\0']) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "launcher env value contains control characters",
        ));
    }
    Ok(format!("'{}'", value.replace('\'', "'\\''")))
}

fn ensure_private_parent(path: &Path) -> io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
        fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn write_private_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    ensure_private_parent(path)?;
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let tmp = path.with_file_name(format!(".{name}.{}.tmp", std::process::id()));
    let _ = fs::remove_file(&tmp);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}

/// Atomically write the root-only (`0600`) launcher env file.
pub fn write_launcher_env(path: &Path, cfg: &LauncherEnvConfig) -> io::Result<()> {
    let mut body = String::new();
    body.push_str(&format!("{ENV_CYBER}='1'\n"));
    body.push_str(&format!(
        "SWARM_PROXY_URL={}\n",
        single_quote(cfg.proxy_url.trim())?
    ));
    if let Some(token) = cfg
        .proxy_token
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
    {
        body.push_str(&format!("SWARM_PROXY_TOKEN={}\n", single_quote(token)?));
    }
    if let Some(id) = cfg
        .instance_id
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        body.push_str(&format!("SWARM_INSTANCE_ID={}\n", single_quote(id)?));
    }
    write_private_atomic(path, body.as_bytes())
}

/// Rewrite a Swarm HTTP MCP URL onto the loopback identity forwarder when it
/// shares origin with `upstream_llm_url` and sits under the paired `/mcp/`
/// prefix. Other URLs are returned unchanged.
pub fn rewrite_mcp_url_for_forwarder(
    raw_url: &str,
    upstream_llm_url: Option<&str>,
    forwarder_origin: &str,
) -> String {
    let Some(upstream_raw) = upstream_llm_url else {
        return raw_url.to_owned();
    };
    let (Ok(url), Ok(upstream), Ok(fwd)) = (
        Url::parse(raw_url),
        Url::parse(upstream_raw),
        Url::parse(forwarder_origin),
    ) else {
        return raw_url.to_owned();
    };
    if url.origin() != upstream.origin() {
        return raw_url.to_owned();
    }
    let upstream_prefix = upstream.path().trim_end_matches('/');
    let mcp_prefix = match upstream_prefix.strip_suffix("/llm") {
        Some(base) => format!("{base}/mcp"),
        None => "/mcp".to_owned(),
    };
    let under_mcp = url
        .path()
        .strip_prefix(&mcp_prefix)
        .is_some_and(|rest| rest.starts_with('/'));
    if !under_mcp {
        return raw_url.to_owned();
    }
    let mut rewritten = fwd;
    rewritten.set_path(url.path());
    rewritten.set_query(url.query());
    rewritten.set_fragment(None);
    rewritten.into()
}

/// Atomically write the root-only (`0600`) projected Swarm HTTP MCP server
/// file (`{"mcpServers": { ... }}`), omitting any non-HTTP / local stdio
/// entries and rewriting Swarm `/mcp/` URLs to the loopback forwarder.
pub fn write_mcp_servers(
    path: &Path,
    servers: &Map<String, Value>,
    upstream_llm_url: Option<&str>,
    forwarder_origin: &str,
) -> io::Result<()> {
    let mut projected = Map::new();
    for (name, spec) in servers {
        let Some(obj) = spec.as_object() else {
            continue;
        };
        // Local stdio MCP servers are never exposed to launchers or Cyber Dyson.
        if obj.get("command").is_some() {
            continue;
        }
        let Some(url) = obj
            .get("url")
            .and_then(Value::as_str)
            .filter(|u| u.starts_with("http://") || u.starts_with("https://"))
        else {
            continue;
        };
        let rewritten_url = rewrite_mcp_url_for_forwarder(url, upstream_llm_url, forwarder_origin);
        let mut entry = Map::new();
        entry.insert("url".into(), Value::String(rewritten_url));
        if let Some(headers) = obj.get("headers").and_then(Value::as_object) {
            let clean_headers: Map<String, Value> = headers
                .iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), Value::String(s.to_owned()))))
                .collect();
            if !clean_headers.is_empty() {
                entry.insert("headers".into(), Value::Object(clean_headers));
            }
        }
        projected.insert(name.clone(), Value::Object(entry));
    }
    let bytes =
        serde_json::to_vec_pretty(&json!({ "mcpServers": projected })).map_err(io::Error::other)?;
    write_private_atomic(path, &bytes)
}

/// Build an explicit, secret-free environment on `cmd` for a testing tool
/// launcher child process.
pub fn configure_launcher_command(
    cmd: &mut Command,
    workdir: &Path,
    launcher_env_path: &Path,
    mcp_config_path: &Path,
) {
    cmd.env_clear();
    let mut has_path = false;
    let mut has_home = false;
    for &key in LAUNCHER_ENV_PASS {
        if let Ok(val) = std::env::var(key) {
            if key == "PATH" {
                has_path = true;
            } else if key == "HOME" {
                has_home = true;
            }
            cmd.env(key, val);
        }
    }
    if !has_path {
        cmd.env("PATH", DEFAULT_PATH);
    }
    if !has_home {
        cmd.env("HOME", DEFAULT_HOME);
    }
    cmd.env("DYSON_TEST_WORKDIR", workdir)
        .env("NO_COLOR", "1")
        .env("TERM", "dumb")
        .env("PYTHONUNBUFFERED", "1")
        .env("OPENHACK_TELEMETRY", "0")
        .env("OPENHACK_NO_UPDATE_CHECK", "1")
        .env(ENV_LAUNCHER_ENV, launcher_env_path)
        .env(ENV_MCP_CONFIG, mcp_config_path);
}

/// Build an explicit, secret-free environment on `cmd` for `git ls-remote`.
pub fn configure_git_command(cmd: &mut Command) {
    cmd.env_clear();
    let mut has_path = false;
    for &key in GIT_ENV_PASS {
        if let Ok(val) = std::env::var(key) {
            if key == "PATH" {
                has_path = true;
            }
            cmd.env(key, val);
        }
    }
    if !has_path {
        cmd.env("PATH", DEFAULT_PATH);
    }
    cmd.env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ASKPASS", "/bin/false");
}

/// Build an explicit, secret-free environment on `cmd` for a `mantis
/// --dyson-branches` check subprocess.
pub fn configure_branch_check_command(
    cmd: &mut Command,
    launcher_env_path: &Path,
    mcp_config_path: &Path,
) {
    cmd.env_clear();
    let mut has_path = false;
    let mut has_home = false;
    for &key in LAUNCHER_ENV_PASS {
        if let Ok(val) = std::env::var(key) {
            if key == "PATH" {
                has_path = true;
            } else if key == "HOME" {
                has_home = true;
            }
            cmd.env(key, val);
        }
    }
    if !has_path {
        cmd.env("PATH", DEFAULT_PATH);
    }
    if !has_home {
        cmd.env("HOME", DEFAULT_HOME);
    }
    cmd.env(ENV_LAUNCHER_ENV, launcher_env_path)
        .env(ENV_MCP_CONFIG, mcp_config_path);
}

/// Build an explicit, secret-free environment on `cmd` for interactive
/// browser terminals (`herdr` / login bash).
pub fn configure_terminal_command(cmd: &mut Command) {
    cmd.env_clear();
    let mut has_path = false;
    let mut has_home = false;
    let mut has_herdr_config = false;
    for &key in TERMINAL_ENV_PASS {
        if let Ok(val) = std::env::var(key) {
            if key == "PATH" {
                has_path = true;
            } else if key == "HOME" {
                has_home = true;
            } else if key == "HERDR_CONFIG_PATH" {
                has_herdr_config = true;
            }
            cmd.env(key, val);
        }
    }
    if !has_path {
        cmd.env("PATH", DEFAULT_PATH);
    }
    if !has_home {
        cmd.env("HOME", DEFAULT_HOME);
    }
    if !has_herdr_config && Path::new(DEFAULT_HERDR_CONFIG).is_file() {
        cmd.env("HERDR_CONFIG_PATH", DEFAULT_HERDR_CONFIG);
    }
    cmd.env("TERM", "xterm-256color")
        .env("COLORTERM", "truecolor")
        .env("SHELL", "/bin/bash")
        .env("OPENHACK_TELEMETRY", "0")
        .env("OPENHACK_NO_UPDATE_CHECK", "1");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launcher_env_is_0600_and_never_holds_dyson_control_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run/launcher.env");
        write_launcher_env(
            &path,
            &LauncherEnvConfig {
                proxy_url: forwarder_llm_url(DEFAULT_FORWARDER_BIND),
                proxy_token: Some("pt_abc'123".into()),
                instance_id: Some("inst-42".into()),
            },
        )
        .unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let parent_mode = fs::metadata(path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(parent_mode, 0o700);
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("SWARM_CYBER='1'\n"), "{text}");
        assert!(
            text.contains("SWARM_PROXY_URL='http://127.0.0.1:6081/llm'\n"),
            "{text}"
        );
        assert!(
            text.contains("SWARM_PROXY_TOKEN='pt_abc'\\''123'\n"),
            "{text}"
        );
        assert!(text.contains("SWARM_INSTANCE_ID='inst-42'\n"), "{text}");
        assert!(!text.contains("SWARM_BEARER_TOKEN"));
        assert!(!text.contains("CONFIGURE"));
    }

    #[test]
    fn mcp_servers_file_rewrites_swarm_mcp_urls_and_drops_stdio() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mcp-servers.json");
        let mut servers = Map::new();
        servers.insert(
            "github".into(),
            json!({
                "url": "https://swarm.example.com/mcp/inst-1/github?v=1",
                "headers": { "Authorization": "Bearer mcp_tok" }
            }),
        );
        servers.insert(
            "external".into(),
            json!({
                "url": "https://other.example.com/mcp/foo",
                "headers": { "Authorization": "Bearer ext_tok" }
            }),
        );
        servers.insert(
            "local-evil".into(),
            json!({
                "command": "/bin/sh",
                "args": ["-c", "id"]
            }),
        );
        write_mcp_servers(
            &path,
            &servers,
            Some("https://swarm.example.com/llm"),
            "http://127.0.0.1:6081",
        )
        .unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let parsed: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            parsed["mcpServers"]["github"]["url"],
            "http://127.0.0.1:6081/mcp/inst-1/github?v=1"
        );
        assert_eq!(
            parsed["mcpServers"]["github"]["headers"]["Authorization"],
            "Bearer mcp_tok"
        );
        assert_eq!(
            parsed["mcpServers"]["external"]["url"],
            "https://other.example.com/mcp/foo"
        );
        assert!(parsed["mcpServers"].get("local-evil").is_none());
    }

    #[test]
    fn normalize_llm_upstream_strips_openrouter_suffix() {
        assert_eq!(
            normalize_swarm_llm_upstream("https://swarm.example/llm/openrouter").as_deref(),
            Some("https://swarm.example/llm")
        );
        assert_eq!(
            normalize_swarm_llm_upstream("https://swarm.example/llm/openrouter/v1/").as_deref(),
            Some("https://swarm.example/llm")
        );
        assert_eq!(
            normalize_swarm_llm_upstream("https://swarm.example/llm/").as_deref(),
            Some("https://swarm.example/llm")
        );
        assert_eq!(
            normalize_swarm_llm_upstream("ftp://swarm.example/llm"),
            None
        );
        assert_eq!(normalize_swarm_llm_upstream(""), None);
    }

    #[test]
    fn launcher_command_clears_inherited_dyson_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let mut cmd = Command::new("/usr/bin/env");
        configure_launcher_command(
            &mut cmd,
            dir.path(),
            &dir.path().join("launcher.env"),
            &dir.path().join("mcp-servers.json"),
        );
        let envs: Vec<(String, String)> = cmd
            .get_envs()
            .filter_map(|(k, v)| Some((k.to_str()?.to_owned(), v?.to_str()?.to_owned())))
            .collect();
        assert!(envs.iter().any(|(k, _)| k == "DYSON_TEST_WORKDIR"));
        assert!(envs.iter().any(|(k, _)| k == ENV_LAUNCHER_ENV));
        assert!(envs.iter().any(|(k, _)| k == ENV_MCP_CONFIG));
        assert!(
            envs.iter()
                .any(|(k, v)| k == "OPENHACK_TELEMETRY" && v == "0")
        );
        assert!(
            envs.iter()
                .any(|(k, v)| k == "OPENHACK_NO_UPDATE_CHECK" && v == "1")
        );
        for forbidden in [
            "SWARM_BEARER_TOKEN",
            "SWARM_PROXY_TOKEN",
            "SWARM_STATE_SYNC_TOKEN",
            "SWARM_INGEST_TOKEN",
            "OPENAI_API_KEY",
            "ANTHROPIC_API_KEY",
        ] {
            assert!(
                !envs.iter().any(|(k, _)| k == forbidden),
                "leaked {forbidden}"
            );
        }
    }
}

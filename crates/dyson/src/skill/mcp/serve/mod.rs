// ===========================================================================
// MCP HTTP server — expose Dyson's workspace tools to Claude Code via MCP.
//
// LEARNING OVERVIEW
//
// What this file does:
//   Implements the *server* side of the Model Context Protocol (MCP).
//   While mod.rs/transport.rs connect Dyson *to* external MCP servers
//   (Dyson as client), this file makes Dyson an MCP *server* — exposing
//   workspace tools to Claude Code so it can read/search/update the
//   agent's workspace files.
//
// Why does Dyson need to be an MCP server?
//   When using Claude Code as the LLM backend (`provider: "claude_code"`),
//   Claude Code runs its own agent loop — Dyson can't inject tools into
//   its loop directly.  But Claude Code *does* support connecting to MCP
//   servers via `--mcp-config`.  So we flip the relationship:
//
//     Normal Dyson:  Dyson agent loop → tool.run() → workspace
//     Claude Code:   Claude Code agent loop → MCP → Dyson HTTP server → workspace
//
//   This way, Claude Code can access the unified `workspace` tool as a
//   first-class structured tool — with a proper JSON schema, validation,
//   and tool_use blocks — without Dyson needing
//   to duplicate Claude Code's built-in tool execution.
//
// Architecture:
//
//   ┌──────────────────────────────────────────────────────────────┐
//   │ Dyson process                                                │
//   │                                                              │
//   │  ┌─────────────────────┐     ┌──────────────────────────┐   │
//   │  │ ClaudeCodeClient    │     │ McpHttpServer            │   │
//   │  │                     │     │ (tokio task)             │   │
//   │  │ 1. Starts server ───┼────▶│ 127.0.0.1:{random_port} │   │
//   │  │ 2. Spawns claude -p │     │                          │   │
//   │  │    --mcp-config     │     │ POST /mcp                │   │
//   │  │    '{"mcpServers":  │     │   ├─ initialize          │   │
//   │  │     {"dyson-        │     │   ├─ notifications/      │   │
//   │  │      workspace":    │     │   │  initialized         │   │
//   │  │      {"type":"sse", │     │   ├─ tools/list          │   │
//   │  │       "url":        │     │   │  → workspace         │   │
//   │  │       "http://...   │     │   │                      │   │
//   │  │       /mcp"}}}'     │     │   │                      │   │
//   │  │                     │     │   └─ tools/call          │   │
//   │  └──────┬──────────────┘     │      → runs Tool impl   │   │
//   │         │ stdin/stdout        └─────────────┬────────────┘   │
//   │         ▼                                   │               │
//   │  ┌──────────────┐                 ┌─────────▼───────┐       │
//   │  │ claude -p    │───HTTP/MCP────▶│ Arc<RwLock<     │       │
//   │  │ subprocess   │                 │   Box<dyn       │       │
//   │  │              │◀───responses────│   Workspace>>>  │       │
//   │  └──────────────┘                 └─────────────────┘       │
//   └──────────────────────────────────────────────────────────────┘
//
// MCP handshake sequence (server perspective):
//
//   1. Claude Code connects to http://127.0.0.1:{port}/mcp
//   2. Sends POST with `initialize` → we respond with capabilities
//   3. Sends POST with `notifications/initialized` → we acknowledge
//   4. Sends POST with `tools/list` → we return the workspace tool definition
//   5. During its agent loop, sends `tools/call` → we execute the tool
//
// HTTP transport details:
//
//   - Binds to 127.0.0.1:0 (loopback only, OS-assigned port)
//   - Loopback-only means no network exposure — only local processes
//     can reach the server
//   - OS-assigned port (port 0) avoids conflicts with other services
//   - Single endpoint: POST /mcp — all JSON-RPC requests go here
//   - Each request is a complete JSON-RPC 2.0 message
//   - Responses are JSON-RPC 2.0 responses
//   - The server runs as a tokio task; `McpServerHandle` aborts it (and
//     its owned `JoinSet` of in-flight connection tasks) when dropped.
//
// Tool execution flow:
//
//   Claude Code calls tools/call with:
//     {"method":"tools/call","params":{"name":"workspace","arguments":{"op":"view","file":"SOUL.md"}}}
//
//   McpHttpServer:
//     1. Looks up "workspace" in its tools HashMap
//     2. Builds a ToolContext with the shared workspace Arc<RwLock<...>>
//     3. Calls tool.run(arguments, &ctx) — same Tool trait used everywhere
//     4. Wraps the ToolOutput in MCP content blocks:
//        {"content":[{"type":"text","text":"# Agent Soul\n..."}],"isError":false}
//     5. Returns as JSON-RPC response
//
//   The tool is the exact same WorkspaceTool that Dyson uses internally —
//   no duplication.
//
// Lifecycle:
//
//   The server's lifetime is tied to the LLM stream:
//     1. ClaudeCodeClient::stream() creates the server + starts it
//     2. The `McpServerHandle` guard is moved into the stream's `keep_alive` bag
//     3. When the stream is dropped (turn complete or cancelled),
//        `McpServerHandle::drop` aborts the accept task, closing the listener
//        and aborting all open connection tasks in its `JoinSet`
//     4. The server stops, active connections close, and the port is freed
//
//   This means a new server is created per LLM turn.  This is fine:
//   binding a TCP socket is ~0.1ms, and each turn takes seconds.
//
// Error handling:
//
//   - JSON parse errors → JSON-RPC -32700 (Parse error)
//   - Unknown methods → JSON-RPC -32601 (Method not found)
//   - Missing params → JSON-RPC -32602 (Invalid params)
//   - Unknown tool name → MCP tool error (isError: true in result)
//   - Tool execution failure → MCP tool error (isError: true)
//   - Non-POST or wrong path → HTTP 404
//
//   Note: MCP distinguishes between JSON-RPC errors (protocol-level)
//   and tool errors (application-level).  An unknown tool returns a
//   successful JSON-RPC response with isError: true in the result,
//   not a JSON-RPC error.  This matches the MCP specification.
// ===========================================================================

use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use tokio::net::TcpListener;
use tokio::task::{JoinHandle, JoinSet};

/// Guard handle for a running [`McpHttpServer`] task.
///
/// Unlike a bare `tokio::task::JoinHandle` (whose `Drop` detaches the task and
/// leaves the listener running until process exit), dropping `McpServerHandle`
/// aborts the accept loop task, which drops both the `TcpListener` and the
/// `JoinSet` of active per-connection tasks.
#[derive(Debug)]
pub struct McpServerHandle {
    handle: JoinHandle<()>,
}

impl McpServerHandle {
    /// Explicitly abort the server task immediately.
    pub fn abort(&self) {
        self.handle.abort();
    }
}

impl Drop for McpServerHandle {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

use dyson_core::error::Result;

/// Maximum number of concurrent connections the MCP server will accept.
const MAX_CONCURRENT_CONNECTIONS: usize = 64;

/// Per-request timeout for MCP request handling.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
use crate::tool::workspace::WorkspaceTool;
use crate::tool::{Tool, ToolContext};
use crate::workspace::WorkspaceHandle;

use super::protocol::{JsonRpcResponse, JsonRpcResponseExt, McpToolDef};

// ---------------------------------------------------------------------------
// McpHttpServer
// ---------------------------------------------------------------------------

/// An in-process HTTP MCP server that exposes workspace tools.
///
/// Binds to `127.0.0.1:0` (OS-assigned port) and handles JSON-RPC 2.0
/// requests from Claude Code over a single POST `/mcp` endpoint.
///
/// ## How it works
///
/// The server wraps Dyson's unified `WorkspaceTool` as an MCP tool
/// definition.  When Claude Code calls `tools/list`, it gets back the tool
/// name, description, and JSON schema.  When it calls `tools/call`, the
/// server delegates to the same `Tool::run()` method that Dyson's own
/// agent loop uses.
///
/// ## Shared state
///
/// The workspace is shared via `WorkspaceHandle`:
/// - Multiple concurrent reads (view, search) proceed in parallel
/// - Writes (update) get exclusive access via the RwLock
/// - The same Arc is shared with Dyson's internal tools if any are
///   running concurrently (e.g., during skill on_load)
///
/// ## Thread safety
///
/// The server spawns a new tokio task per TCP connection, and a service_fn
/// closure per HTTP request.  All share the same `Arc<McpHttpServer>`,
/// which is `Send + Sync` because:
/// - `HashMap<String, Arc<dyn Tool>>` is immutable after construction
/// - `WorkspaceHandle` is designed for concurrent access
pub struct McpHttpServer {
    /// The agent's workspace, shared with other parts of Dyson.
    ///
    /// Used to construct a `ToolContext` for each `tools/call` invocation.
    /// The RwLock ensures safe concurrent access: reads are parallel,
    /// writes are exclusive.
    workspace: WorkspaceHandle,

    /// Workspace tools indexed by name for O(1) dispatch.
    ///
    /// Populated once in `new()` with the unified `WorkspaceTool`, plus any
    /// extra non-agent-only tools the agent forwards.  Never modified after
    /// construction.
    tools: HashMap<String, Arc<dyn Tool>>,

    /// Authentication handler for validating incoming requests.
    ///
    /// Uses `BearerTokenAuth` by default — generates a 64 hex-char token
    /// from 32 bytes of CSPRNG output.  Every request must include
    /// `Authorization: Bearer <token>`.  Zeroize is handled by the Auth
    /// implementation.
    auth: Arc<dyn crate::auth::Auth>,

    /// The bearer token string, stored separately for passing to Claude Code
    /// via `--mcp-config`.  The `Auth` trait doesn't expose the raw token
    /// (by design — not all auth schemes have one), so we keep it here.
    bearer_token: String,
}

impl McpHttpServer {
    /// Create a new MCP server exposing workspace tools.
    ///
    /// Instantiates the three workspace tools (view, search, update) and
    /// indexes them by name for O(1) lookup during `tools/call`.
    ///
    /// ## Parameters
    ///
    /// - `workspace`: Shared workspace reference.  The same Arc can be
    ///   (and typically is) shared with Dyson's own internal tool context.
    ///
    /// ## Example
    ///
    /// ```ignore
    /// let ws: WorkspaceHandle = /* ... */;
    /// let server = Arc::new(McpHttpServer::new(ws, HashMap::new()));
    /// let (port, handle, token) = server.start().await?;
    /// ```
    pub fn new(workspace: WorkspaceHandle, extra_tools: HashMap<String, Arc<dyn Tool>>) -> Self {
        Self::new_inner(workspace, extra_tools, true)
    }

    /// Create an MCP server that exposes only forwarded Dyson tools.
    ///
    /// Long-running controllers build their shared provider registry before
    /// constructing a per-chat workspace. CLI providers must still receive
    /// external MCP tools in that path, but attaching an unrelated or dummy
    /// `workspace` tool would be misleading and could cross agent boundaries.
    /// Keep an isolated in-memory context for tools that do not need a
    /// workspace and omit the workspace capability entirely.
    pub fn new_tools_only(extra_tools: HashMap<String, Arc<dyn Tool>>) -> Self {
        let workspace: WorkspaceHandle = Arc::new(tokio::sync::RwLock::new(Box::new(
            crate::workspace::InMemoryWorkspace::new(),
        )));
        Self::new_inner(workspace, extra_tools, false)
    }

    fn new_inner(
        workspace: WorkspaceHandle,
        extra_tools: HashMap<String, Arc<dyn Tool>>,
        include_workspace: bool,
    ) -> Self {
        let mut tools: HashMap<String, Arc<dyn Tool>> = HashMap::new();

        // Create the unified workspace tool.  This is the same Tool impl
        // used by Dyson's own agent loop — we're just wrapping it in MCP.
        if include_workspace {
            let workspace_tool = Arc::new(WorkspaceTool) as Arc<dyn Tool>;
            tools.insert(workspace_tool.name().to_string(), workspace_tool);
        }

        // Merge in extra (non-agent-only) tools from the agent.
        for (name, tool) in extra_tools {
            tools.insert(name, tool);
        }

        let bearer_auth = crate::auth::BearerTokenAuth::generate();
        let bearer_token = bearer_auth.token().to_string();

        Self {
            workspace,
            tools,
            auth: Arc::new(bearer_auth),
            bearer_token,
        }
    }

    /// Returns the bearer token required to authenticate requests.
    pub fn bearer_token(&self) -> &str {
        &self.bearer_token
    }

    /// Start the HTTP server on a random loopback port.
    ///
    /// Binds to `127.0.0.1:0` (loopback-only, OS-assigned port) and spawns
    /// a tokio task that accepts connections in a loop.  Each connection
    /// gets its own spawned task for concurrent request handling.
    ///
    /// ## Returns
    ///
    /// `(port, server_handle, bearer_token)` where:
    /// - `port`: The OS-assigned port number.  Used to construct the MCP
    ///   config JSON passed to Claude Code via `--mcp-config`.
    /// - `server_handle`: An [`McpServerHandle`] guard that aborts the accept
    ///   loop (and its owned `JoinSet` of active connection tasks) on `Drop`,
    ///   closing the listener and revoking the turn's server as soon as the
    ///   stream is dropped.
    /// - `bearer_token`: The token that must be included in the
    ///   `Authorization: Bearer <token>` header of every request.
    ///
    /// ## Why loopback-only?
    ///
    /// Security.  The MCP server requires a per-session bearer token and
    /// binds to 127.0.0.1 so only local processes can connect.  The token
    /// is generated at startup and passed to Claude Code via `--mcp-config`.
    /// Together, loopback binding + bearer auth ensure that only the
    /// intended `claude -p` subprocess can access the workspace.
    ///
    /// ## Why port 0?
    ///
    /// Avoids port conflicts.  The OS picks an available ephemeral port.
    /// Since a new server is created per LLM turn (and turns are
    /// serialized), there's never more than one server running.
    ///
    /// ## Connection handling
    ///
    /// Uses hyper's HTTP/1.1 server with one-connection-per-task inside a
    /// [`JoinSet`] owned by the accept loop task, so aborting the accept loop
    /// tears down both the listener and any open keep-alive connections.
    pub async fn start(self: Arc<Self>) -> Result<(u16, McpServerHandle, String)> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        assert!(
            addr.ip().is_loopback(),
            "MCP server must bind to loopback only — got {addr}"
        );
        let port = addr.port();

        tracing::info!(port = port, "MCP HTTP server listening");

        let server = Arc::clone(&self);
        let semaphore = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_CONNECTIONS));
        let handle = tokio::spawn(async move {
            let mut connections: JoinSet<()> = JoinSet::new();
            loop {
                // Accept a new TCP connection while reaping finished
                // connection tasks so the JoinSet stays bounded.
                let (stream, _addr) = tokio::select! {
                    biased;
                    Some(_) = connections.join_next(), if !connections.is_empty() => continue,
                    accepted = listener.accept() => match accepted {
                        Ok(conn) => conn,
                        Err(e) => {
                            tracing::warn!(error = %e, "MCP server accept error");
                            continue;
                        }
                    },
                };

                // Enforce connection limit via semaphore.
                let permit = match semaphore.clone().try_acquire_owned() {
                    Ok(p) => p,
                    Err(_) => {
                        tracing::warn!("MCP server at connection limit, dropping connection");
                        continue;
                    }
                };

                // Spawn a task per connection owned by `connections`, so
                // dropping/aborting the accept loop aborts open connections too.
                let server = Arc::clone(&server);
                connections.spawn(async move {
                    let _permit = permit;
                    let io = TokioIo::new(stream);
                    let service = service_fn(move |req| {
                        let server = Arc::clone(&server);
                        async move {
                            match tokio::time::timeout(REQUEST_TIMEOUT, server.handle_request(req))
                                .await
                            {
                                Ok(resp) => Ok::<_, Infallible>(resp),
                                Err(_) => {
                                    tracing::warn!("MCP request timed out");
                                    Ok(json_response(
                                        StatusCode::GATEWAY_TIMEOUT,
                                        &serde_json::json!({"error": "request timeout"}),
                                    ))
                                }
                            }
                        }
                    });

                    if let Err(e) = http1::Builder::new().serve_connection(io, service).await {
                        tracing::debug!(error = %e, "MCP HTTP connection error");
                    }
                });
            }
        });

        let token = self.bearer_token.clone();
        Ok((port, McpServerHandle { handle }, token))
    }

    async fn authorize_http_request(
        &self,
        req: &Request<hyper::body::Incoming>,
    ) -> std::result::Result<(), Box<Response<Full<Bytes>>>> {
        if req.method() != hyper::Method::POST || req.uri().path() != "/mcp" {
            return Err(Box::new(json_response(
                StatusCode::NOT_FOUND,
                &serde_json::json!({
                    "error": "not found"
                }),
            )));
        }

        // Authenticate the request via the Auth trait.
        if self.auth.validate_request(req.headers()).await.is_err() {
            tracing::warn!("MCP server: rejected unauthorized request");
            return Err(Box::new(json_response(
                StatusCode::UNAUTHORIZED,
                &serde_json::json!({
                    "error": "unauthorized"
                }),
            )));
        }

        Ok(())
    }

    async fn read_bounded_body(
        req: Request<hyper::body::Incoming>,
    ) -> std::result::Result<Bytes, Box<Response<Full<Bytes>>>> {
        // Read the full request body with a size limit.
        //
        // MCP requests are small (tool arguments are typically a few KB at
        // most) so buffering the entire body is fine.  The size check
        // prevents a misbehaving client from sending gigabytes and causing
        // OOM.
        const MAX_REQUEST_BODY: usize = 10 * 1024 * 1024; // 10 MB

        if let Some(content_length) = req.headers().get("content-length")
            && let Ok(len) = content_length.to_str().unwrap_or("0").parse::<usize>()
            && len > MAX_REQUEST_BODY
        {
            tracing::warn!(
                content_length = len,
                "MCP server: rejecting oversized request"
            );
            return Err(Box::new(json_response(
                StatusCode::BAD_REQUEST,
                &serde_json::json!({
                    "error": "request body too large"
                }),
            )));
        }

        // `Limited` stops reading once the cap is crossed, so a chunked
        // body with no (or a lying) Content-Length cannot be buffered
        // past MAX_REQUEST_BODY before the check fires.
        match http_body_util::Limited::new(req.into_body(), MAX_REQUEST_BODY)
            .collect()
            .await
        {
            Ok(collected) => Ok(collected.to_bytes()),
            Err(e) if e.is::<http_body_util::LengthLimitError>() => {
                tracing::warn!("MCP server: rejecting oversized request body");
                Err(Box::new(json_response(
                    StatusCode::BAD_REQUEST,
                    &serde_json::json!({
                        "error": "request body too large"
                    }),
                )))
            }
            Err(e) => {
                tracing::warn!(error = %e, "MCP server: failed to read request body");
                Err(Box::new(json_response(
                    StatusCode::BAD_REQUEST,
                    &serde_json::json!({
                        "error": "failed to read body"
                    }),
                )))
            }
        }
    }

    fn parse_json_rpc_body(
        body: &[u8],
    ) -> std::result::Result<serde_json::Value, Box<Response<Full<Bytes>>>> {
        // Parse the JSON-RPC request envelope.
        serde_json::from_slice(body).map_err(|e| {
            tracing::warn!(error = %e, "MCP server: invalid JSON");
            Box::new(json_response(
                StatusCode::BAD_REQUEST,
                &json_rpc_wire(&JsonRpcResponse::rpc_error(None, -32700, "Parse error")),
            ))
        })
    }

    /// Route an incoming HTTP request to the JSON-RPC dispatcher.
    ///
    /// ## Request validation
    ///
    /// Only `POST /mcp` is accepted.  Everything else gets a 404.
    /// This single-endpoint design matches the MCP HTTP transport spec:
    /// all JSON-RPC messages go to one URL, distinguished by the `method`
    /// field in the JSON body.
    ///
    /// ## Processing pipeline
    ///
    /// 1. Validate method + path → 404 if wrong
    /// 2. Read the full request body into memory
    /// 3. Parse as JSON → JSON-RPC -32700 if invalid
    /// 4. Extract `id`, `method`, and `params` fields
    /// 5. Dispatch to the appropriate handler
    /// 6. Serialize the response as JSON and return
    ///
    /// ## Error responses
    ///
    /// - Non-POST or wrong path → HTTP 404 with `{"error":"not found"}`
    /// - Body read failure → HTTP 400
    /// - Invalid JSON → HTTP 400 with JSON-RPC error code -32700
    /// - All other errors → HTTP 200 with JSON-RPC error in response body
    ///   (per JSON-RPC spec, transport errors use HTTP status codes, but
    ///   application errors are returned in the JSON-RPC response)
    async fn handle_request(&self, req: Request<hyper::body::Incoming>) -> Response<Full<Bytes>> {
        if let Err(resp) = self.authorize_http_request(&req).await {
            return *resp;
        }
        let body = match Self::read_bounded_body(req).await {
            Ok(body) => body,
            Err(resp) => return *resp,
        };
        let json = match Self::parse_json_rpc_body(&body) {
            Ok(json) => json,
            Err(resp) => return *resp,
        };

        // Extract the standard JSON-RPC 2.0 fields.
        //
        // - `id`: Request identifier.  Notifications have no id.  We pass
        //   it through so the response matches the request.
        // - `method`: The MCP method name (e.g., "initialize", "tools/call")
        // - `params`: Method-specific parameters (optional)
        let id = json.get("id").and_then(serde_json::Value::as_u64);
        let method = json["method"].as_str().unwrap_or("");
        let params = json.get("params").cloned();

        tracing::debug!(method = method, id = ?id, "MCP server: handling request");

        let response = self.dispatch(id, method, params).await;
        // JSON-RPC notifications deliberately have no response envelope.
        // Streamable HTTP acknowledges a successfully processed notification
        // with 202 and an empty body; returning `{ "id": null, ... }` makes
        // strict MCP clients (including Codex/rmcp) reject the handshake.
        if id.is_none() {
            return Response::builder()
                .status(StatusCode::ACCEPTED)
                .body(Full::new(Bytes::new()))
                .unwrap();
        }
        json_response(StatusCode::OK, &json_rpc_wire(&response))
    }

    /// Dispatch a JSON-RPC method to the appropriate handler.
    ///
    /// ## Supported methods
    ///
    /// | Method                      | Handler              | Description |
    /// |-----------------------------|----------------------|-------------|
    /// | `initialize`                | `handle_initialize`  | MCP handshake — return server capabilities |
    /// | `notifications/initialized` | `handle_notification`| Post-handshake acknowledgment |
    /// | `tools/list`                | `handle_tools_list`  | Return workspace tool definitions |
    /// | `tools/call`                | `handle_tools_call`  | Execute a workspace tool |
    ///
    /// Unknown methods return JSON-RPC error code -32601 (Method not found).
    ///
    /// ## Why this set of methods?
    ///
    /// These are the minimum methods required by the MCP specification for
    /// a tool-providing server.  `initialize` + `notifications/initialized`
    /// perform the capability negotiation handshake.  `tools/list` lets the
    /// client discover available tools.  `tools/call` executes them.
    ///
    /// Beyond tools we expose the agent's workspace files as MCP
    /// *resources* (`resources/list` + `resources/read`) and back URI
    /// autocompletion with `completion/complete`.  We do not implement
    /// `prompts/*` or server-originated `sampling/*` / `logging` /
    /// `*/list_changed` notifications: this per-turn POST→response
    /// transport has no channel to push server-originated messages, so
    /// advertising those capabilities would be dishonest.
    async fn dispatch(
        &self,
        id: Option<u64>,
        method: &str,
        params: Option<serde_json::Value>,
    ) -> JsonRpcResponse {
        match method {
            "initialize" => self.handle_initialize(id),
            "notifications/initialized" => self.handle_notification(id),
            "tools/list" => self.handle_tools_list(id),
            "tools/call" => self.handle_tools_call(id, params).await,
            "resources/list" => self.handle_resources_list(id).await,
            "resources/templates/list" => self.handle_resource_templates_list(id),
            "resources/read" => self.handle_resources_read(id, params).await,
            "prompts/list" => self.handle_prompts_list(id).await,
            "prompts/get" => self.handle_prompts_get(id, params).await,
            "completion/complete" => self.handle_completion_complete(id, params).await,
            _ => JsonRpcResponse::rpc_error(id, -32601, format!("Method not found: {method}")),
        }
    }

    /// Handle the `initialize` method — the first message in the MCP handshake.
    ///
    /// Returns the server's capabilities and identity.  We declare:
    /// - `protocolVersion`: "2024-11-05" (the MCP spec version we implement)
    /// - `capabilities.tools`: `{}` (we provide tools — the empty object
    ///   signals "yes, I have tools; call tools/list to discover them")
    /// - `serverInfo`: name + version for debugging
    ///
    /// The client (Claude Code) uses this to confirm protocol compatibility
    /// and to know which MCP features the server supports.
    fn handle_initialize(&self, id: Option<u64>) -> JsonRpcResponse {
        JsonRpcResponse::success(
            id,
            serde_json::json!({
                "protocolVersion": "2024-11-05",
                "capabilities": {
                    "tools": {},
                    // Workspace files are exposed as read-only resources.
                    // We can't push notifications over this transport, so
                    // neither `subscribe` nor `listChanged` is offered.
                    "resources": { "subscribe": false, "listChanged": false },
                    // Workspace skills (skills/*/SKILL.md) are exposed as
                    // prompts.  listChanged is false for the same reason.
                    "prompts": { "listChanged": false },
                    // `completion/complete` backs URI autocompletion.
                    "completions": {}
                },
                "serverInfo": {
                    "name": "dyson-workspace",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }),
        )
    }

    /// Handle the `notifications/initialized` notification.
    ///
    /// This is the second message in the MCP handshake.  The client sends
    /// it after processing the `initialize` response to signal that it's
    /// ready to proceed.  Per the MCP spec, notifications don't require a
    /// response (no `id`), but Claude Code sends one anyway, so we return
    /// an empty result to keep things clean.
    fn handle_notification(&self, id: Option<u64>) -> JsonRpcResponse {
        JsonRpcResponse::success(id, serde_json::json!({}))
    }

    /// Handle `tools/list` — return definitions for all workspace tools.
    ///
    /// Converts each `Arc<dyn Tool>` into an `McpToolDef` containing:
    /// - `name`: The tool's unique identifier (e.g., "workspace")
    /// - `description`: Human-readable description (shown to the LLM)
    /// - `inputSchema`: JSON Schema for the tool's parameters
    ///
    /// Claude Code uses this response to register the tools as available
    /// capabilities.  The LLM then sees these tool definitions and can
    /// decide to call them via `tools/call`.
    fn handle_tools_list(&self, id: Option<u64>) -> JsonRpcResponse {
        let tool_defs: Vec<McpToolDef> = self
            .tools
            .iter()
            .map(|(advertised_name, tool)| McpToolDef {
                // The registry key is the provider-safe advertised name.
                // A remote MCP tool's own name may contain dots (for example
                // `agents.list`), while Codex expects `agents_list` and sends
                // that exact advertised name back to tools/call.
                name: advertised_name.clone(),
                description: Some(tool.description().to_string()),
                input_schema: Some(tool.input_schema()),
                // Dyson's exposed tools run inline, not as MCP tasks.
                execution: None,
            })
            .collect();

        JsonRpcResponse::success(id, serde_json::json!({ "tools": tool_defs }))
    }

    /// Handle `tools/call` — execute a workspace tool and return its output.
    ///
    /// ## MCP tools/call request format
    ///
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 3,
    ///   "method": "tools/call",
    ///   "params": {
    ///     "name": "workspace",
    ///     "arguments": { "op": "view", "file": "SOUL.md" }
    ///   }
    /// }
    /// ```
    ///
    /// ## MCP tools/call response format
    ///
    /// ```json
    /// {
    ///   "id": 3,
    ///   "result": {
    ///     "content": [{ "type": "text", "text": "# Agent Soul\n..." }],
    ///     "isError": false
    ///   }
    /// }
    /// ```
    ///
    /// ## Processing steps
    ///
    /// 1. Validate `params` exists and contains a `name` field
    /// 2. Look up the tool by name in the HashMap
    /// 3. Extract `arguments` (default to `{}` if missing)
    /// 4. Build a `ToolContext` with the shared workspace reference
    /// 5. Call `tool.run(arguments, &ctx)` — the same method Dyson's
    ///    agent loop uses for any tool
    /// 6. Wrap the `ToolOutput` in MCP content blocks
    ///
    /// ## Error handling
    ///
    /// - Missing params → JSON-RPC error -32602 (Invalid params)
    /// - Missing tool name → JSON-RPC error -32602
    /// - Unknown tool → MCP tool error (isError: true in result body)
    /// - Tool execution failure → MCP tool error with error message
    ///
    /// Note the distinction: protocol validation errors use JSON-RPC error
    /// codes; tool-level failures use the MCP `isError` field in the
    /// result.  This matches the MCP spec's error model.
    async fn handle_tools_call(
        &self,
        id: Option<u64>,
        params: Option<serde_json::Value>,
    ) -> JsonRpcResponse {
        // -- Validate the request --

        let params = match params {
            Some(p) => p,
            None => {
                return JsonRpcResponse::rpc_error(id, -32602, "Missing params");
            }
        };

        let tool_name = match params["name"].as_str() {
            Some(n) => n,
            None => {
                return JsonRpcResponse::rpc_error(id, -32602, "Missing tool name in params");
            }
        };

        // -- Look up the tool --

        let tool = match self.tools.get(tool_name) {
            Some(t) => Arc::clone(t),
            None => {
                return JsonRpcResponse::tool_result(
                    id,
                    format!("Unknown tool: {tool_name}"),
                    true,
                );
            }
        };

        let arguments = params
            .get("arguments")
            .cloned()
            .unwrap_or(serde_json::json!({}));

        // -- Build the tool execution context --
        //
        // ToolContext is the same struct used everywhere in Dyson.  We
        // provide the workspace reference so workspace tools can access
        // the shared state.  The working_dir and env are defaults since
        // workspace tools don't use them (they're for BashTool).
        let ctx = ToolContext {
            workspace: Some(Arc::clone(&self.workspace)),
            ..ToolContext::new(std::env::current_dir().unwrap_or_default())
        };

        // -- Execute the tool and format the response --
        //
        // tool.run() returns Result<ToolOutput>.  We map both cases to
        // MCP response format: Ok → content + isError from ToolOutput,
        // Err → content with error message + isError: true.
        match tool.run(&arguments, &ctx).await {
            Ok(output) => JsonRpcResponse::tool_result(id, output.content, output.is_error),
            Err(e) => JsonRpcResponse::tool_result(id, format!("Tool error: {e}"), true),
        }
    }

    /// Handle `resources/list` — advertise every workspace file as an MCP
    /// resource under the `workspace://` scheme.
    ///
    /// These are the same files the `workspace` tool's `view` op exposes,
    /// so listing them adds no new read surface — it just gives MCP
    /// clients a discoverable, addressable catalogue.  The workspace
    /// backend already curates which files exist (identity, memory,
    /// journals), so there is nothing extra to filter here.
    async fn handle_resources_list(&self, id: Option<u64>) -> JsonRpcResponse {
        let names = {
            let ws = self.workspace.read().await;
            ws.list_files()
        };
        let resources: Vec<serde_json::Value> = names
            .into_iter()
            .map(|name| {
                serde_json::json!({
                    "uri": format!("{WORKSPACE_URI_SCHEME}{name}"),
                    "name": name,
                    "mimeType": "text/plain"
                })
            })
            .collect();
        JsonRpcResponse::success(id, serde_json::json!({ "resources": resources }))
    }

    /// Handle `resources/templates/list`.  We address files by exact name,
    /// not by parameterized URI template, so the list is empty — but the
    /// method must exist for spec conformance once `resources` is advertised.
    fn handle_resource_templates_list(&self, id: Option<u64>) -> JsonRpcResponse {
        JsonRpcResponse::success(id, serde_json::json!({ "resourceTemplates": [] }))
    }

    /// Handle `resources/read` — return the contents of a `workspace://`
    /// resource as a `TextResourceContents` block.
    ///
    /// Unknown URIs return JSON-RPC `-32002` (the MCP convention for
    /// "resource not found"); a malformed/foreign-scheme URI is `-32602`.
    async fn handle_resources_read(
        &self,
        id: Option<u64>,
        params: Option<serde_json::Value>,
    ) -> JsonRpcResponse {
        let Some(uri) = params.as_ref().and_then(|p| p["uri"].as_str()) else {
            return JsonRpcResponse::rpc_error(id, -32602, "Missing resource uri");
        };
        let Some(name) = uri.strip_prefix(WORKSPACE_URI_SCHEME) else {
            return JsonRpcResponse::rpc_error(
                id,
                -32602,
                format!("Unsupported resource uri scheme: {uri}"),
            );
        };
        let content = {
            let ws = self.workspace.read().await;
            ws.get(name)
        };
        match content {
            Some(text) => JsonRpcResponse::success(
                id,
                serde_json::json!({
                    "contents": [{
                        "uri": uri,
                        "mimeType": "text/plain",
                        "text": text
                    }]
                }),
            ),
            None => JsonRpcResponse::rpc_error(id, -32002, format!("Resource not found: {uri}")),
        }
    }

    /// Handle `prompts/list` — expose each workspace skill
    /// (`skills/<name>/SKILL.md`) as an MCP prompt.  The skill's name is
    /// the directory basename; the description is the SKILL.md's first
    /// non-empty line (sans leading `#`), truncated.
    async fn handle_prompts_list(&self, id: Option<u64>) -> JsonRpcResponse {
        let dirs = {
            let ws = self.workspace.read().await;
            ws.skill_dirs()
        };
        let prompts: Vec<serde_json::Value> = dirs
            .iter()
            .filter_map(|dir| {
                let name = dir.file_name()?.to_str()?.to_string();
                let description = skill_description(dir);
                Some(serde_json::json!({
                    "name": name,
                    "description": description,
                    // Skills take no structured arguments via MCP — the
                    // SKILL.md body is the whole prompt.
                    "arguments": []
                }))
            })
            .collect();
        JsonRpcResponse::success(id, serde_json::json!({ "prompts": prompts }))
    }

    /// Handle `prompts/get` — return a skill's SKILL.md body as a single
    /// user prompt message.  Unknown names return `-32602`.
    async fn handle_prompts_get(
        &self,
        id: Option<u64>,
        params: Option<serde_json::Value>,
    ) -> JsonRpcResponse {
        let Some(name) = params.as_ref().and_then(|p| p["name"].as_str()) else {
            return JsonRpcResponse::rpc_error(id, -32602, "Missing prompt name");
        };
        let dirs = {
            let ws = self.workspace.read().await;
            ws.skill_dirs()
        };
        let dir = dirs
            .iter()
            .find(|d| d.file_name().and_then(|n| n.to_str()) == Some(name));
        let Some(dir) = dir else {
            return JsonRpcResponse::rpc_error(id, -32602, format!("Unknown prompt: {name}"));
        };
        match std::fs::read_to_string(dir.join("SKILL.md")) {
            Ok(body) => JsonRpcResponse::success(
                id,
                serde_json::json!({
                    "description": skill_description(dir),
                    "messages": [{
                        "role": "user",
                        "content": { "type": "text", "text": body }
                    }]
                }),
            ),
            Err(e) => JsonRpcResponse::rpc_error(id, -32603, format!("failed to read skill: {e}")),
        }
    }

    /// Handle `completion/complete` — autocompletion for resource URIs.
    ///
    /// We complete `ref/resource` URI arguments against the workspace file
    /// list (prefix match on the `workspace://` URI).  `ref/prompt` and
    /// anything else yield an empty completion, which is the spec-correct
    /// "no suggestions" response.
    async fn handle_completion_complete(
        &self,
        id: Option<u64>,
        params: Option<serde_json::Value>,
    ) -> JsonRpcResponse {
        let ref_type = params
            .as_ref()
            .and_then(|p| p["ref"]["type"].as_str())
            .unwrap_or("");
        let partial = params
            .as_ref()
            .and_then(|p| p["argument"]["value"].as_str())
            .unwrap_or("");

        let values: Vec<String> = if ref_type == "ref/resource" {
            let names = {
                let ws = self.workspace.read().await;
                ws.list_files()
            };
            names
                .into_iter()
                .map(|name| format!("{WORKSPACE_URI_SCHEME}{name}"))
                .filter(|uri| uri.starts_with(partial))
                .take(MAX_COMPLETION_VALUES)
                .collect()
        } else {
            vec![]
        };

        // Spec caps `values` at 100 and reports total/hasMore separately.
        let total = values.len();
        JsonRpcResponse::success(
            id,
            serde_json::json!({
                "completion": {
                    "values": values,
                    "total": total,
                    "hasMore": false
                }
            }),
        )
    }
}

/// First non-empty, non-frontmatter line of a skill's `SKILL.md`, with any
/// leading Markdown heading markers stripped, truncated for use as a
/// prompt description.  Returns an empty string when the file is missing
/// or unreadable (the prompt still lists, just without a blurb).
fn skill_description(dir: &std::path::Path) -> String {
    let Ok(body) = std::fs::read_to_string(dir.join("SKILL.md")) else {
        return String::new();
    };
    let mut in_frontmatter = false;
    for (idx, raw) in body.lines().enumerate() {
        let line = raw.trim();
        // Skip a leading `---` YAML frontmatter block.
        if idx == 0 && line == "---" {
            in_frontmatter = true;
            continue;
        }
        if in_frontmatter {
            if line == "---" {
                in_frontmatter = false;
            }
            continue;
        }
        if line.is_empty() {
            continue;
        }
        let cleaned = line.trim_start_matches('#').trim();
        return cleaned.chars().take(200).collect();
    }
    String::new()
}

/// URI scheme under which the agent's workspace files are exposed as MCP
/// resources.
const WORKSPACE_URI_SCHEME: &str = "workspace://";

/// MCP spec caps a single `completion/complete` response at 100 values.
const MAX_COMPLETION_VALUES: usize = 100;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Build an HTTP response with a JSON body.
///
/// Serializes `body` to JSON and returns an HTTP response with
/// `Content-Type: application/json` and the specified status code.
///
/// Used by all handlers to produce consistent response formatting.
/// The `unwrap()` on `Response::builder()` is safe because we're
/// constructing a response with valid, hardcoded headers.
fn json_response<T: serde::Serialize>(status: StatusCode, body: &T) -> Response<Full<Bytes>> {
    let json = serde_json::to_vec(body).unwrap_or_default();
    Response::builder()
        .status(status)
        .header("Content-Type", "application/json")
        .body(Full::new(Bytes::from(json)))
        .unwrap()
}

/// Render the shared response type as a standards-compliant JSON-RPC wire
/// envelope. The shared DTO predates its use as an HTTP server response and
/// intentionally has no `jsonrpc` field; MCP clients require that field and
/// require exactly one of `result` or `error` to be present.
fn json_rpc_wire(response: &JsonRpcResponse) -> serde_json::Value {
    let mut body = serde_json::Map::new();
    body.insert("jsonrpc".to_owned(), serde_json::json!("2.0"));
    body.insert("id".to_owned(), serde_json::json!(response.id));
    if let Some(result) = response.result.as_ref() {
        body.insert("result".to_owned(), result.clone());
    } else if let Some(error) = response.error.as_ref() {
        body.insert(
            "error".to_owned(),
            serde_json::to_value(error).unwrap_or_else(
                |_| serde_json::json!({"code": -32603, "message": "Internal error"}),
            ),
        );
    }
    serde_json::Value::Object(body)
}

#[cfg(test)]
mod tests;

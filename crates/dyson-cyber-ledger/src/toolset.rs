//! The Glitch board's tool set, transport-neutral, from JSON arguments to a
//! JSON result, for an authenticated [`Principal`] (a run's capability, a
//! parent-agent session, or an attached reviewer or analyst). "Board" is
//! what agents see; the ledger is the storage under it.
//!
//! - One job per listed tool: orient (`board_status`), read
//!   (`search_board`, `read_thread`, `read_event`, `read_updates`,
//!   `list_findings`, `list_tasks`), write (`post`, the task tools, the
//!   finding tools, `request_run`).
//!
//! - No tool takes an actor, an investigation, a path or any authority
//!   field: arguments are read field by field and everything else is
//!   dropped. The principal decides who writes and where.
//! - Every string of ledger content in a result is wrapped by
//!   [`crate::untrusted`]. Values the server generated and validated
//!   (event, run and investigation IDs, `seq`, kinds, states, statuses,
//!   timestamps) are left bare so they can be passed back; see
//!   DESIGN-NOTES.md.
//! - Hits are capped at 20 of 500 characters; threads page by 20; report
//!   excerpts come in 24 KiB chunks through a [`ReportReader`], only when
//!   the principal has the evidence flag.
//! - Tool-call result excerpts reach an agent only through `read_event` on
//!   that call.
//! - `request_run` (an analyst attachment only) is the exception to
//!   "dropped": a field it does not know is refused, so a proposed run can
//!   never carry authority (an engagement, an auth file, a source run).

use std::collections::BTreeSet;
use std::sync::Arc;

use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::attach::Attachment;
use crate::authz::may_write_as;
use crate::error::{LedgerError, Result};
use crate::findings::FindingStatus;
use crate::ids::valid_id;
use crate::ledger::Ledger;
use crate::model::{Actor, Draft, Event, EventKind, Ref, RefKind};
use crate::search::{Cursor, Group, Hit, SearchQuery};
use crate::targets::{TargetKey, TargetType, normalise, product_value};
use crate::tasks::{LEASE_DEFAULT, LEASE_MAX, LEASE_MIN, TaskOutcome, TaskState, TaskView};
use crate::untrusted;
use crate::viewer::{Caller, WriteBudget};
use dyson_common::cyber_ledger::{AttachedRole, Audience, RUN_REQUEST_INSTRUCTION_MAX, listed};

/// Hits per `search_board` call.
pub const SEARCH_HITS: usize = 20;
/// Characters of text per hit.
pub const HIT_CHARS: usize = 500;
/// Events per `read_thread`, `read_updates` and `list_tasks` page.
pub const THREAD_PAGE: u32 = 20;
/// Bytes per report chunk.
pub const REPORT_CHUNK: usize = 24 * 1024;
/// Most bytes of one serialised tool result: the socket protocol's lines
/// are at most 32 KiB, envelope included.
pub const RESULT_BUDGET: usize = 30 * 1024;
/// Characters of each event body in a thread page (the full text is one
/// `read_event` away).
pub const THREAD_CHARS: usize = 1_000;

fn size(value: &Value) -> usize {
    serde_json::to_vec(value).map_or(usize::MAX, |bytes| bytes.len())
}

/// Who is calling: the actor, home investigation and read set are fixed
/// when the principal is built and never come from tool arguments.
#[derive(Debug, Clone)]
pub struct Principal {
    pub(crate) caller: Caller,
    pub(crate) evidence: bool,
    pub(crate) kind: PrincipalKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrincipalKind {
    Run { run_id: String },
    Session { session_id: String },
    Attachment { attachment_id: String },
}

impl Principal {
    /// A harness run's capability.
    pub fn run(
        user_id: &str,
        harness: &str,
        run_id: &str,
        home: &str,
        read_set: impl IntoIterator<Item = String>,
        evidence: bool,
        budget: Arc<WriteBudget>,
    ) -> Result<Self> {
        Ok(Self {
            caller: Caller::run(user_id, harness, run_id, home, read_set, budget)?,
            evidence,
            kind: PrincipalKind::Run {
                run_id: run_id.to_owned(),
            },
        })
    }

    /// Glitch's parent agent in one session.
    pub fn session(
        user_id: &str,
        session_id: &str,
        home: &str,
        read_set: impl IntoIterator<Item = String>,
        evidence: bool,
        budget: Option<Arc<WriteBudget>>,
    ) -> Result<Self> {
        Ok(Self {
            caller: Caller::parent_agent(user_id, session_id, home, read_set, budget)?,
            evidence,
            kind: PrincipalKind::Session {
                session_id: session_id.to_owned(),
            },
        })
    }

    /// An attached reviewer, from [`Ledger::attachment`].
    pub fn attachment(attachment: &Attachment) -> Result<Self> {
        Ok(Self {
            caller: attachment.caller()?,
            evidence: attachment.evidence,
            kind: PrincipalKind::Attachment {
                attachment_id: attachment.attachment_id.clone(),
            },
        })
    }

    pub fn caller(&self) -> &Caller {
        &self.caller
    }

    pub fn kind(&self) -> &PrincipalKind {
        &self.kind
    }

    pub fn evidence(&self) -> bool {
        self.evidence
    }

    /// The attached role, for an attachment (`None` for anything else).
    pub fn attached_role(&self) -> Option<AttachedRole> {
        match self.kind {
            PrincipalKind::Attachment { .. } => {
                Some(self.caller.role.unwrap_or(AttachedRole::Reviewer))
            }
            _ => None,
        }
    }

    fn may_call(&self, name: &str) -> bool {
        listed(self.audience()).contains(&name)
    }

    /// The role word `board_status` reports.
    fn role_word(&self) -> &'static str {
        match self.kind {
            PrincipalKind::Run { .. } => "run",
            PrincipalKind::Session { .. } => "session",
            PrincipalKind::Attachment { .. } => self
                .attached_role()
                .unwrap_or(AttachedRole::Reviewer)
                .as_str(),
        }
    }

    pub(crate) fn audience(&self) -> Audience {
        match &self.kind {
            PrincipalKind::Run { .. } => Audience::Run,
            PrincipalKind::Session { .. } => Audience::Session,
            PrincipalKind::Attachment { .. } => Audience::Attached {
                role: self.attached_role().unwrap_or(AttachedRole::Reviewer),
                evidence: self.evidence,
            },
        }
    }
}

/// A chunk of one report file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportChunk {
    pub text: String,
    pub offset: u64,
    pub total: u64,
}

/// Glitch's safe report reader (`runs.rs` `files`): reads an allowlisted
/// report of a run by name, never by path.
pub trait ReportReader: Send + Sync {
    fn read(
        &self,
        run_id: &str,
        name: &str,
        offset: u64,
        max: usize,
    ) -> std::result::Result<ReportChunk, String>;
}

/// A reader that has no reports.
pub struct NoReports;

impl ReportReader for NoReports {
    fn read(&self, _: &str, _: &str, _: u64, _: usize) -> std::result::Result<ReportChunk, String> {
        Err("No such report".into())
    }
}

/// A tool error: an HTTP-like code and a message the server wrote.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ToolError {
    pub code: u16,
    pub message: String,
}

impl ToolError {
    pub fn new(code: u16, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    fn invalid(message: impl Into<String>) -> Self {
        Self::new(400, message)
    }
}

impl From<LedgerError> for ToolError {
    fn from(error: LedgerError) -> Self {
        let code = error.status();
        // Agents read "board"; the storage's own words stay in its errors
        // (Glitch's UI reads them), so the agent-facing ones are made here.
        let message = match error {
            LedgerError::NotFound => "Not found".to_owned(),
            LedgerError::Io(_) | LedgerError::Index(_) => {
                "The board could not be read or written".to_owned()
            }
            LedgerError::ReadOnly(reason) => format!(
                "The board is read-only for now ({}); nothing was written, try again later",
                reason.replace("ledger", "board")
            ),
            LedgerError::BudgetExhausted => {
                "Your write budget is spent; nothing was written".to_owned()
            }
            LedgerError::QuotaExceeded(scope) => format!(
                "The board is full ({} quota); nothing was written",
                match scope {
                    crate::error::QuotaScope::Investigation => "investigation",
                    crate::error::QuotaScope::Root => "VM",
                }
            ),
            other => other.to_string(),
        };
        Self { code, message }
    }
}

/// Every tool name, in the order `tools/list` gives them (each principal
/// is listed a subset; see [`tool_schemas`]).
pub const TOOL_NAMES: [&str; 18] = dyson_common::cyber_ledger::LISTED;

/// Longest `wait_seconds` of `read_updates` and `claim_task`.
pub const MAX_WAIT_SECONDS: u64 = 20;

/// The longest a `request_run` validation may take.
pub const RUN_REQUEST_CHECK_TIME: std::time::Duration = std::time::Duration::from_secs(45);

/// What an analyst asks for with `request_run`: exactly these fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunRequestFields {
    /// A harness ID (`strix`, `surface`, ...).
    pub harness: String,
    pub target: String,
    pub mode: Option<String>,
    /// At most [`RUN_REQUEST_INSTRUCTION_MAX`] characters; may be empty.
    pub instruction: String,
}

/// What the harness's agent-facing validation found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedRunRequest {
    /// The run needs the operator's engagement boundary for `target_host`.
    pub needs_engagement: bool,
    /// The target's host as the URL parser normalises it (punycode), when
    /// the target names one.
    pub target_host: Option<String>,
}

/// Glitch's validation of a proposed run through the harness's
/// agent-facing path, with no session grants (the ledger has no harness
/// types). Blocking: it may reach the network (a repository's default
/// branch). The error is told to the agent as is.
pub trait RunRequestValidator: Send + Sync {
    fn validate(
        &self,
        request: &RunRequestFields,
    ) -> std::result::Result<ValidatedRunRequest, String>;
}

/// A validator that accepts nothing: run requests are not available.
pub struct NoRunRequests;

impl RunRequestValidator for NoRunRequests {
    fn validate(&self, _: &RunRequestFields) -> std::result::Result<ValidatedRunRequest, String> {
        Err("Run requests are not available here".into())
    }
}

/// A target that names a path on this VM rather than a remote system.
fn local_target(target: &str) -> bool {
    let target = target.trim_start();
    target.starts_with('/')
        || target.starts_with('.')
        || target.starts_with('~')
        || target.starts_with('\\')
        || target.to_ascii_lowercase().starts_with("file:")
}

/// MCP `tools/list` for this principal: `{"tools": [...]}`. Runs do not
/// get `review_finding`; attached agents get no `create_finding` or
/// `add_evidence`; a reviewer no `create_task`; only an analyst attachment
/// gets `request_run`. Built from the same source as
/// [`crate::attached_tool_schemas`].
pub fn tool_schemas(principal: &Principal) -> Value {
    dyson_common::cyber_ledger::schemas(principal.audience())
}

// ---- rendering: every board string wrapped ----

fn cut(text: &str, chars: usize) -> String {
    let mut out: String = text.chars().take(chars).collect();
    if text.chars().count() > chars {
        out.push('…');
    }
    out
}

fn wrap(text: &str, chars: Option<usize>) -> Value {
    Value::String(untrusted(&match chars {
        Some(chars) => cut(text, chars),
        None => text.to_owned(),
    }))
}

/// A server-made identifier or enum: plain characters only.
fn structural(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 200
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b':' | b'.'))
}

/// Keys of `data` whose values are server-made IDs, enums or timestamps.
const STRUCTURAL_KEYS: [&str; 21] = [
    "decision",
    "request",
    "finding",
    "status",
    "verdict",
    "severity",
    "relation",
    "from",
    "to_target",
    "state",
    "target",
    "run_id",
    "session_id",
    "type",
    "content_state",
    "role",
    "reason",
    "task",
    "depends_on",
    "outcome",
    "lease_until",
];

fn render_data(value: &Value, key: Option<&str>, chars: Option<usize>) -> Value {
    match value {
        Value::String(text) => {
            if key.is_some_and(|key| STRUCTURAL_KEYS.contains(&key)) && structural(text) {
                Value::String(text.clone())
            } else {
                wrap(text, chars)
            }
        }
        // A list of IDs (`depends_on`) keeps its key's rule.
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| render_data(item, key, chars))
                .collect(),
        ),
        Value::Object(map) => {
            let mut out = Map::new();
            for (name, item) in map {
                // Keys of free-form objects (tool arguments) are wrapped too.
                let label = if structural(name) {
                    name.clone()
                } else {
                    untrusted(name)
                };
                // Label values are agent text whatever their key.
                let child = if key == Some("labels") {
                    None
                } else {
                    Some(name.as_str())
                };
                out.insert(label, render_data(item, child, chars));
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

fn render_event(event: &Event, chars: Option<usize>) -> Value {
    let refs: Vec<Value> = event
        .refs
        .iter()
        .map(|reference| {
            let mut out = json!({"kind": reference.kind, "id": if structural(&reference.id) { json!(reference.id) } else { wrap(&reference.id, None) }});
            for (key, value) in [
                ("name", &reference.name),
                ("run_id", &reference.run_id),
                ("version", &reference.version),
                ("branch", &reference.branch),
                ("commit", &reference.commit),
            ] {
                if let Some(value) = value {
                    out[key] = wrap(value, None);
                }
            }
            out
        })
        .collect();
    let mut out = json!({
        "id": event.id,
        "investigation": event.investigation(),
        "seq": event.seq,
        "kind": event.kind,
        "at": event.at,
        "actor": {
            "kind": event.actor.kind.as_str(),
            "run_id": event.actor.run_id,
            "session_id": event.actor.session_id,
            "attachment_id": event.actor.attachment_id.as_deref().map(|id| wrap(id, None)),
        },
        "taint": event.taint,
        "thread_id": event.thread_id,
        "body": wrap(&event.body, chars),
        "refs": refs,
    });
    if !event.data.is_null() {
        out["data"] = render_data(&event.data, None, chars);
    }
    if let Some(at) = &event.native_at {
        out["native_at"] = wrap(at, None);
    }
    out
}

fn render_key(key: &TargetKey) -> Value {
    json!({"type": key.kind, "value": wrap(&key.value, None)})
}

fn render_hit(group: &str, hit: &Hit) -> Value {
    let mut out = render_event(&hit.event, Some(HIT_CHARS));
    out["group"] = json!(group);
    if let Some(tag) = &hit.tag {
        out["tag"] = render_data(
            &serde_json::to_value(tag).unwrap_or(Value::Null),
            None,
            None,
        );
    }
    out
}

// ---- argument parsing: only named fields are read ----

fn text_arg(args: &Value, key: &str) -> Option<String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

fn required(args: &Value, key: &str) -> std::result::Result<String, ToolError> {
    text_arg(args, key).ok_or_else(|| ToolError::invalid(format!("`{key}` is required")))
}

fn number_arg(args: &Value, key: &str) -> std::result::Result<Option<u64>, ToolError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .map(Some)
            .ok_or_else(|| ToolError::invalid(format!("`{key}` must be a non-negative integer"))),
    }
}

/// Refs as an agent may give them: typed links the server resolves. Refs
/// to an investigation are dropped (that is an authority field).
fn refs_arg(args: &Value) -> std::result::Result<Vec<Ref>, ToolError> {
    let Some(items) = args.get("refs") else {
        return Ok(Vec::new());
    };
    let items = items
        .as_array()
        .ok_or_else(|| ToolError::invalid("`refs` must be a list"))?;
    let mut refs = Vec::new();
    for item in items {
        let kind = item
            .get("kind")
            .and_then(|kind| serde_json::from_value::<RefKind>(kind.clone()).ok())
            .ok_or_else(|| ToolError::invalid("Each ref needs a known kind"))?;
        if kind == RefKind::Investigation {
            continue;
        }
        let id = item
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| ToolError::invalid("Each ref needs an id"))?;
        let mut reference = Ref::new(kind, id);
        match kind {
            RefKind::Report => reference.name = text_arg(item, "name"),
            RefKind::Scan => reference.run_id = text_arg(item, "run_id"),
            RefKind::Target => {
                reference.version = text_arg(item, "version");
                reference.branch = text_arg(item, "branch");
                reference.commit = text_arg(item, "commit");
            }
            _ => {}
        }
        refs.push(reference);
    }
    Ok(refs)
}

fn target_arg(text: &str) -> std::result::Result<TargetKey, ToolError> {
    let (kind, value) = text
        .split_once(':')
        .and_then(|(kind, value)| TargetType::parse(kind).map(|kind| (kind, value)))
        .ok_or_else(|| {
            ToolError::invalid("`target` is type:value (site, domain, repository, product)")
        })?;
    let value = match kind {
        TargetType::Product => match value.split_once('/') {
            Some((vendor, name)) => product_value(Some(vendor), name),
            None => product_value(None, value),
        },
        other => normalise(other, value),
    }
    .map_err(ToolError::invalid)?;
    Ok(TargetKey::new(kind, value))
}

fn draft_common(mut draft: Draft, args: &Value) -> std::result::Result<Draft, ToolError> {
    draft.refs.extend(refs_arg(args)?);
    draft.idempotency_key = text_arg(args, "idempotency_key");
    Ok(draft)
}

fn written(event: &Event) -> Value {
    json!({"id": event.id, "seq": event.seq, "kind": event.kind, "thread_id": event.thread_id})
}

/// The tool set over one ledger.
pub struct ToolSet {
    ledger: Arc<Ledger>,
    reports: Arc<dyn ReportReader>,
    run_requests: Arc<dyn RunRequestValidator>,
}

impl ToolSet {
    /// A tool set whose `request_run` refuses everything
    /// ([`NoRunRequests`]); see [`ToolSet::with_run_requests`].
    pub fn new(ledger: Arc<Ledger>, reports: Arc<dyn ReportReader>) -> Self {
        Self {
            ledger,
            reports,
            run_requests: Arc::new(NoRunRequests),
        }
    }

    /// Validate `request_run` with Glitch's harnesses.
    #[must_use]
    pub fn with_run_requests(mut self, validator: Arc<dyn RunRequestValidator>) -> Self {
        self.run_requests = validator;
        self
    }

    pub fn ledger(&self) -> &Arc<Ledger> {
        &self.ledger
    }

    /// Call one tool. Unknown tools are 404.
    pub async fn call(
        &self,
        principal: &Principal,
        name: &str,
        args: &Value,
    ) -> std::result::Result<Value, ToolError> {
        let args = if args.is_null() { &json!({}) } else { args };
        if !args.is_object() {
            return Err(ToolError::invalid("Arguments must be an object"));
        }
        if !principal.may_call(name) {
            return Err(ToolError::new(404, "No such tool"));
        }
        match name {
            "board_status" => self.board_status(principal).await,
            "search_board" => self.search(principal, args).await,
            "read_thread" => self.read_thread(principal, args).await,
            "read_event" => self.read_event(principal, args).await,
            "read_updates" => self.read_updates(principal, args).await,
            "list_findings" => self.list_findings(principal, args).await,
            "list_tasks" => self.list_tasks(principal, args).await,
            "post" => self.post(principal, args).await,
            "create_task" => self.create_task(principal, args).await,
            "claim_task" => self.claim_task(principal, args).await,
            "renew_task" => self.renew_task(principal, args).await,
            "complete_task" => self.complete_task(principal, args).await,
            "release_task" => self.release_task(principal, args).await,
            "create_finding" => self.finding_action(principal, args, "create").await,
            "add_evidence" => self.finding_action(principal, args, "evidence").await,
            "propose_status" => self.finding_action(principal, args, "propose").await,
            "review_finding" => self.post_review(principal, args).await,
            "request_run" => self.request_run(principal, args).await,
            _ => Err(ToolError::new(404, "No such tool")),
        }
    }

    fn home(principal: &Principal) -> &str {
        principal.caller.home().unwrap_or_default()
    }

    async fn search(
        &self,
        principal: &Principal,
        args: &Value,
    ) -> std::result::Result<Value, ToolError> {
        let mut query = SearchQuery::new(text_arg(args, "query").unwrap_or_default());
        query.limit = SEARCH_HITS as u32;
        if let Some(target) = text_arg(args, "target") {
            query.target = Some(target_arg(&target)?);
        }
        if let Some(group) = text_arg(args, "group") {
            query.group = Some(
                serde_json::from_value::<Group>(json!(group))
                    .map_err(|_| ToolError::invalid("Unknown group"))?,
            );
        }
        if let Some(kind) = text_arg(args, "kind") {
            query.kinds = vec![
                serde_json::from_value::<EventKind>(json!(kind))
                    .map_err(|_| ToolError::invalid("Unknown kind"))?,
            ];
        }
        query.actor_kind = text_arg(args, "actor");
        if let Some(status) = text_arg(args, "status") {
            query.status = Some(
                FindingStatus::parse(&status)
                    .ok_or_else(|| ToolError::invalid("Unknown status"))?,
            );
        }
        query.run_id = text_arg(args, "run");
        query.since = text_arg(args, "since");
        query.until = text_arg(args, "until");
        query.include_proposed = args
            .get("include_proposed")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        query.relevance = text_arg(args, "order").as_deref() == Some("relevance");
        if let Some(cursor) = text_arg(args, "cursor") {
            if query.relevance {
                query.offset = cursor
                    .parse()
                    .map_err(|_| ToolError::invalid("Unknown cursor"))?;
            } else {
                let mut parts = cursor.rsplitn(3, ':');
                let (Some(seq), Some(epoch), Some(investigation)) =
                    (parts.next(), parts.next(), parts.next())
                else {
                    return Err(ToolError::invalid("Unknown cursor"));
                };
                let (Ok(seq), Ok(epoch)) = (seq.parse(), epoch.parse()) else {
                    return Err(ToolError::invalid("Unknown cursor"));
                };
                if !valid_id(investigation) {
                    return Err(ToolError::invalid("Unknown cursor"));
                }
                query.cursor = Some(Cursor {
                    investigation: investigation.to_owned(),
                    epoch,
                    seq,
                });
            }
        }
        let results = self
            .ledger
            .search(principal.caller.viewer(), &query)
            .await?;
        let mut hits = Vec::new();
        let mut more = 0usize;
        let mut not_shown = 0usize;
        let mut push = |hit: Value| {
            if hits.len() < SEARCH_HITS {
                hits.push(hit);
            } else {
                more += 1;
            }
        };
        let mut resolved = Vec::new();
        let mut next_cursor = None;
        for target in &results.resolved {
            resolved.push(json!({
                "target": render_key(&target.target),
                "same_domain": target.same_domain.iter().map(render_key).collect::<Vec<_>>(),
            }));
            for hit in &target.direct.hits {
                push(render_hit("direct", hit));
            }
            if let Some(next) = &target.direct.next {
                next_cursor = Some(format!(
                    "{}:{}:{}",
                    next.investigation, next.epoch, next.seq
                ));
            }
            for related in &target.related.hits {
                let mut out = render_hit("related", &related.hit);
                out["path"] = Value::Array(
                    related
                        .path
                        .iter()
                        .map(|step| {
                            json!({
                                "relation": step.relation,
                                "from": render_key(&step.from),
                                "to": render_key(&step.to),
                                "confirmed_by": step.confirmed_by,
                                "investigation": step.investigation,
                                "version": step.version.as_deref().map(|v| wrap(v, None)),
                            })
                        })
                        .collect(),
                );
                out["version_matched"] = json!(related.version_matched);
                push(out);
            }
            not_shown += target.related.more_not_shown as usize;
            for link in &target.proposed {
                push(json!({
                    "group": "proposed",
                    "link": link.link,
                    "relation": link.rel,
                    "from": render_key(&link.from),
                    "to": render_key(&link.to),
                    "state": link.state,
                    "proposed_by": link.proposer,
                    "event": link.first_event,
                    "investigation": link.investigation,
                }));
            }
        }
        for hit in &results.text_mentions.hits {
            let mut out = render_hit("text", hit);
            out["unlinked"] = json!(true);
            push(out);
        }
        if let Some(next) = &results.text_mentions.next {
            next_cursor = Some(format!(
                "{}:{}:{}",
                next.investigation, next.epoch, next.seq
            ));
        }
        if let Some(offset) = results.text_mentions.next_offset {
            next_cursor = Some(offset.to_string());
        }
        let mut out =
            json!({"resolved": resolved, "hits": hits, "more_not_shown": more + not_shown});
        // More pages exist; with `group` set the cursor fetches them.
        out["more_available"] = json!(next_cursor.is_some());
        if query.group.is_some()
            && let Some(cursor) = next_cursor
        {
            out["next_cursor"] = json!(cursor);
        }
        if let Some(coverage) = results.coverage {
            out["coverage"] = serde_json::to_value(coverage).unwrap_or(Value::Null);
        }
        // Fit the protocol's line: drop the last hits, counting them.
        while size(&out) > RESULT_BUDGET {
            let Some(hits) = out["hits"].as_array_mut() else {
                break;
            };
            if hits.pop().is_none() {
                break;
            }
            out["more_not_shown"] = json!(out["more_not_shown"].as_u64().unwrap_or(0) + 1);
        }
        Ok(out)
    }

    async fn read_thread(
        &self,
        principal: &Principal,
        args: &Value,
    ) -> std::result::Result<Value, ToolError> {
        let thread = required(args, "thread")?;
        let after = number_arg(args, "after")?.unwrap_or(0);
        let investigation = thread
            .parse::<crate::ids::EventId>()
            .map_err(|()| ToolError::from(LedgerError::NotFound))?
            .investigation;
        let events = self
            .ledger
            .thread(
                principal.caller.viewer(),
                &investigation,
                &thread,
                after,
                THREAD_PAGE,
            )
            .await?;
        let full = events.len() == THREAD_PAGE as usize;
        let mut rendered: Vec<(u64, Value)> = events
            .iter()
            .map(|event| (event.seq, render_event(event, Some(THREAD_CHARS))))
            .collect();
        let mut cut = false;
        let page = |rendered: &[(u64, Value)], more: bool| {
            json!({
                "events": rendered.iter().map(|(_, event)| event.clone()).collect::<Vec<_>>(),
                "next_after": more.then(|| rendered.last().map(|(seq, _)| *seq)).flatten(),
            })
        };
        while rendered.len() > 1 && size(&page(&rendered, true)) > RESULT_BUDGET {
            rendered.pop();
            cut = true;
        }
        Ok(page(&rendered, full || cut))
    }

    async fn read_event(
        &self,
        principal: &Principal,
        args: &Value,
    ) -> std::result::Result<Value, ToolError> {
        let id = required(args, "event")?;
        let provenance = self
            .ledger
            .provenance(principal.caller.viewer(), &id)
            .await?;
        // Only reports of runs filed where this principal may read: checked
        // again here, before any report byte is read, whatever the event
        // was allowed to cite when it was written.
        let viewer = principal.caller.viewer();
        let reports: Vec<&Ref> = provenance
            .event
            .refs
            .iter()
            .filter(|reference| reference.kind == RefKind::Report)
            .filter(|reference| self.ledger.run_readable(viewer, &reference.id))
            .collect();
        let mut out = json!({
            "event": render_event(&provenance.event, None),
            "thread_root": provenance.thread_root.as_ref().map(|event| render_event(event, Some(HIT_CHARS))),
            "cited": provenance.cited.iter().map(|event| render_event(event, Some(HIT_CHARS))).collect::<Vec<_>>(),
            "cited_by": provenance.cited_by,
            "reports": reports.iter().enumerate().map(|(index, reference)| json!({
                "report": index,
                "run_id": reference.id,
                "name": wrap(reference.name.as_deref().unwrap_or_default(), None),
            })).collect::<Vec<_>>(),
            "evidence": principal.evidence,
        });
        if let Some(link) = &provenance.link {
            out["link"] = json!({
                "state": link.state,
                "first_event": link.first_event,
                "state_event": link.state_event,
                "proposed_by": link.proposer,
            });
        }
        if number_arg(args, "report")?.is_none() {
            // Fit the line: fewer cited events, then a shorter event.
            while size(&out) > RESULT_BUDGET {
                if out["cited"].as_array_mut().and_then(Vec::pop).is_some() {
                    out["cited_truncated"] = json!(true);
                    continue;
                }
                if out["cited_by"].as_array_mut().and_then(Vec::pop).is_some() {
                    continue;
                }
                out["event"] = render_event(&provenance.event, Some(2_000));
                out["thread_root"] = Value::Null;
                break;
            }
        }
        if let Some(index) = number_arg(args, "report")? {
            if !principal.evidence {
                return Err(ToolError::new(
                    403,
                    "This capability does not allow reading reports",
                ));
            }
            let reference = usize::try_from(index)
                .ok()
                .and_then(|index| reports.get(index))
                .ok_or_else(|| ToolError::new(404, "No such report on this event"))?;
            let offset = number_arg(args, "offset")?.unwrap_or(0);
            let chunk = self
                .reports
                .read(
                    &reference.id,
                    reference.name.as_deref().unwrap_or_default(),
                    offset,
                    REPORT_CHUNK,
                )
                .map_err(|_| ToolError::new(404, "The report could not be read"))?;
            // With a report chunk the answer is the chunk and the event's
            // ID: the chunk is shortened (at a character boundary) until
            // the escaped JSON fits the protocol's line.
            let mut text = chunk.text;
            loop {
                let end = chunk.offset + text.len() as u64;
                let answer = json!({
                    "event": {"id": provenance.event.id},
                    "report": {
                        "run_id": reference.id,
                        "offset": chunk.offset,
                        "total": chunk.total,
                        "next_offset": (end < chunk.total).then_some(end),
                        "text": wrap(&text, None),
                    },
                });
                if size(&answer) <= RESULT_BUDGET || text.is_empty() {
                    return Ok(answer);
                }
                let mut keep = text.len() * 3 / 4;
                while !text.is_char_boundary(keep) {
                    keep -= 1;
                }
                text.truncate(keep);
            }
        }
        Ok(out)
    }

    async fn list_findings(
        &self,
        principal: &Principal,
        args: &Value,
    ) -> std::result::Result<Value, ToolError> {
        let home = Self::home(principal);
        let offset =
            usize::try_from(number_arg(args, "offset")?.unwrap_or(0)).unwrap_or(usize::MAX);
        let status = match text_arg(args, "status") {
            Some(status) => Some(FindingStatus::parse(&status).ok_or_else(|| {
                ToolError::invalid(
                    "`status` is candidate, reproduced, not_reproduced, rejected, duplicate or ready_for_review",
                )
            })?),
            None => None,
        };
        let findings: Vec<_> = self
            .ledger
            .findings(principal.caller.viewer(), home)
            .await?
            .into_iter()
            .filter(|finding| status.is_none_or(|status| finding.status == status))
            .collect();
        let total = findings.len();
        let mut out = json!({
            "total": total,
            "findings": findings.iter().skip(offset).map(|finding| json!({
                "id": finding.id,
                "run_id": finding.run_id,
                "native_id": wrap(&finding.native_id, None),
                "title": wrap(&finding.title, Some(HIT_CHARS)),
                "created_by": finding.created_by.kind.as_str(),
                "status": finding.status,
                "status_event": finding.status_event,
                "open_proposals": finding.open_proposals.iter().map(|proposal| json!({
                    "event": proposal.event_id,
                    "status": proposal.status,
                    "proposed_by": proposal.actor.kind.as_str(),
                    "at": proposal.at,
                })).collect::<Vec<_>>(),
                "evidence": finding.evidence,
                "reviews": finding.reviews,
            })).collect::<Vec<_>>()
        });
        let mut shown = total.saturating_sub(offset);
        while shown > 1 && size(&out) > RESULT_BUDGET {
            if let Some(list) = out["findings"].as_array_mut() {
                list.pop();
            }
            shown -= 1;
        }
        if offset.saturating_add(shown) < total {
            out["next_offset"] = json!(offset + shown);
        }
        Ok(out)
    }

    async fn post_review(
        &self,
        principal: &Principal,
        args: &Value,
    ) -> std::result::Result<Value, ToolError> {
        let mut data = json!({
            "finding": required(args, "finding")?,
            "verdict": required(args, "verdict")?,
        });
        if let Some(severity) = text_arg(args, "severity") {
            data["severity"] = json!(severity);
        }
        let body = args
            .get("body")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let mut draft = Draft::new(EventKind::Review, body).with_data(data);
        draft.idempotency_key = text_arg(args, "idempotency_key");
        let event = self
            .ledger
            .append(&principal.caller, Self::home(principal), draft)
            .await?;
        Ok(written(&event))
    }
    /// `request_run` (analyst only): exactly `{harness, target, mode?,
    /// instruction?}`, validated by Glitch's harness through its
    /// agent-facing path with no grants, then appended as `run_request`.
    /// The ledger counts the budgets under the investigation's write lock.
    async fn request_run(
        &self,
        principal: &Principal,
        args: &Value,
    ) -> std::result::Result<Value, ToolError> {
        if let Some(key) = args.as_object().and_then(|map| {
            map.keys()
                .find(|key| !["harness", "target", "mode", "instruction"].contains(&key.as_str()))
        }) {
            return Err(ToolError::invalid(format!(
                "Unknown field `{}`: a run request is harness, target, mode and instruction",
                cut(key, 64)
            )));
        }
        let string = |key: &str| -> std::result::Result<Option<String>, ToolError> {
            match args.get(key) {
                None | Some(Value::Null) => Ok(None),
                Some(Value::String(text)) => Ok(Some(text.trim().to_owned())),
                Some(_) => Err(ToolError::invalid(format!("`{key}` must be text"))),
            }
        };
        let harness = string("harness")?
            .filter(|text| !text.is_empty())
            .ok_or_else(|| ToolError::invalid("`harness` is required"))?;
        let target = string("target")?
            .filter(|text| !text.is_empty())
            .ok_or_else(|| ToolError::invalid("`target` is required"))?;
        let mode = string("mode")?.filter(|text| !text.is_empty());
        let instruction = string("instruction")?.unwrap_or_default();
        if instruction.chars().count() > RUN_REQUEST_INSTRUCTION_MAX {
            return Err(ToolError::invalid(format!(
                "The instruction is over {RUN_REQUEST_INSTRUCTION_MAX} characters"
            )));
        }
        if local_target(&target) {
            return Err(ToolError::invalid(
                "A requested run cannot target a local path",
            ));
        }
        let request = RunRequestFields {
            harness,
            target,
            mode,
            instruction,
        };
        // Budgets first: validation may reach the network, so a call over
        // budget never gets that far, and every call that does is counted.
        self.ledger.reserve_run_request(&principal.caller).await?;
        let validator = Arc::clone(&self.run_requests);
        let checked = request.clone();
        let validated = tokio::time::timeout(
            RUN_REQUEST_CHECK_TIME,
            tokio::task::spawn_blocking(move || validator.validate(&checked)),
        )
        .await
        .map_err(|_| ToolError::new(422, "The request could not be checked in time"))?
        .map_err(|_| ToolError::new(500, "The request could not be checked"))?
        .map_err(|message| ToolError::new(422, message))?;
        let mut data = json!({
            "harness": request.harness,
            "target": request.target,
            "needs_engagement": validated.needs_engagement,
        });
        if let Some(mode) = request.mode {
            data["mode"] = json!(mode);
        }
        if let Some(host) = validated.target_host {
            data["target_host"] = json!(host);
        }
        let draft = Draft::new(EventKind::RunRequest, request.instruction).with_data(data);
        let event = self
            .ledger
            .append(&principal.caller, Self::home(principal), draft)
            .await?;
        Ok(written(&event))
    }
}

/// The names of the tools this principal may call.
pub fn tool_names(principal: &Principal) -> BTreeSet<&'static str> {
    listed(principal.audience()).into_iter().collect()
}

// ---- the board tools: orient, updates, tasks ----

fn render_actor(actor: &Actor) -> Value {
    json!({
        "kind": actor.kind.as_str(),
        "run_id": actor.run_id,
        "session_id": actor.session_id,
        "attachment_id": actor.attachment_id.as_deref().map(|id| {
            if structural(id) { json!(id) } else { wrap(id, None) }
        }),
    })
}

fn render_labels(labels: &std::collections::BTreeMap<String, String>) -> Value {
    render_data(&json!(labels), Some("labels"), None)
}

/// A task as a list shows it: the title cut to `chars`, never the body.
fn render_task(view: &TaskView, chars: Option<usize>) -> Value {
    let row = &view.row;
    let claimed = view.state == TaskState::Claimed;
    json!({
        "id": row.id,
        "thread_id": row.id,
        "title": wrap(&row.title, chars),
        "labels": render_labels(&row.labels),
        "state": view.state,
        "depends_on": row.depends_on,
        "blocked_by": view.blocked_by,
        "holder": row.holder.as_ref().filter(|_| claimed).map(render_actor),
        "lease_until": row.lease_until.as_ref().filter(|_| claimed),
        "outcome": row.outcome,
        "created_by": row.created_by.kind.as_str(),
        "at": row.at,
    })
}

/// `label` / `labels`: an object of text values.
fn labels_arg(
    args: &Value,
    key: &str,
) -> std::result::Result<Option<std::collections::BTreeMap<String, String>>, ToolError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Object(map)) => map
            .iter()
            .map(|(name, value)| {
                value
                    .as_str()
                    .map(|value| (name.clone(), value.to_owned()))
                    .ok_or_else(|| {
                        ToolError::invalid(format!("`{key}` is an object of text values"))
                    })
            })
            .collect::<std::result::Result<_, _>>()
            .map(Some),
        Some(_) => Err(ToolError::invalid(format!(
            "`{key}` is an object of text values, e.g. {{\"area\": \"auth\"}}"
        ))),
    }
}

fn wait_arg(args: &Value) -> std::result::Result<std::time::Duration, ToolError> {
    let seconds = number_arg(args, "wait_seconds")?.unwrap_or(0);
    if seconds > MAX_WAIT_SECONDS {
        return Err(ToolError::invalid(format!(
            "`wait_seconds` is 0 to {MAX_WAIT_SECONDS}"
        )));
    }
    Ok(std::time::Duration::from_secs(seconds))
}

fn lease_arg(args: &Value) -> std::result::Result<Option<u64>, ToolError> {
    match number_arg(args, "lease_seconds").map_err(|_| {
        ToolError::invalid(format!(
            "`lease_seconds` is {LEASE_MIN} to {LEASE_MAX} (default {LEASE_DEFAULT})"
        ))
    })? {
        Some(seconds) => Ok(Some(crate::tasks::lease_ok(seconds)?)),
        None => Ok(None),
    }
}

fn body_arg(args: &Value) -> String {
    args.get("body")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn labels_match(
    filter: Option<&std::collections::BTreeMap<String, String>>,
    view: &TaskView,
) -> bool {
    filter.is_none_or(|filter| {
        filter
            .iter()
            .all(|(key, value)| view.row.labels.get(key) == Some(value))
    })
}

impl ToolSet {
    /// Where a live lease ends, as an instant on the runtime's clock.
    fn lease_ends(&self, view: &TaskView) -> Option<tokio::time::Instant> {
        if view.state != TaskState::Claimed {
            return None;
        }
        let until = crate::tasks::parse_time(view.row.lease_until.as_deref()?)?;
        let left = (until - self.ledger.clock()).to_std().ok()?;
        Some(tokio::time::Instant::now() + left + std::time::Duration::from_millis(20))
    }

    async fn board_status(&self, principal: &Principal) -> std::result::Result<Value, ToolError> {
        let home = Self::home(principal);
        let viewer = principal.caller.viewer();
        let view = self.ledger.investigation(viewer, home).await?;
        let latest = self.ledger.latest_seq(viewer, home)?;
        let events = self.ledger.event_count(viewer, home).await?;
        let tasks = self.ledger.tasks(viewer, home).await?;
        let findings = self.ledger.findings(viewer, home).await?;
        let (questions, open_questions) = self.ledger.open_questions(viewer, home, 5).await?;
        let actor = &principal.caller.actor;
        let me = actor.key();
        let mut task_counts = Map::new();
        for state in [
            TaskState::Ready,
            TaskState::Blocked,
            TaskState::Claimed,
            TaskState::Done,
            TaskState::Failed,
        ] {
            let count = tasks.iter().filter(|task| task.state == state).count();
            task_counts.insert(state.as_str().to_owned(), json!(count));
        }
        let ready: Vec<Value> = tasks
            .iter()
            .filter(|task| task.state == TaskState::Ready)
            .take(5)
            .map(|task| render_task(task, Some(200)))
            .collect();
        let mine: Vec<&TaskView> = tasks
            .iter()
            .filter(|task| {
                task.state == TaskState::Claimed
                    && task
                        .row
                        .holder
                        .as_ref()
                        .is_some_and(|holder| holder.key() == me)
            })
            .collect();
        let mut by_status = Map::new();
        let mut proposals = 0usize;
        for finding in &findings {
            let count = by_status
                .entry(finding.status.as_str().to_owned())
                .or_insert(json!(0));
            *count = json!(count.as_u64().unwrap_or(0) + 1);
            proposals += finding.open_proposals.len();
        }
        let may_write: Vec<&str> = EventKind::ALL
            .into_iter()
            .filter(|kind| may_write_as(&actor.kind, principal.caller.role, *kind, None))
            .map(EventKind::as_str)
            .collect();
        let mut out = json!({
            "investigation": {
                "id": home,
                "title": view.title.as_deref().map(|title| wrap(title, Some(HIT_CHARS))),
                "target": view.target_description.as_deref().map(|text| wrap(text, Some(1_000))),
                "program": view.program.as_deref().map(|text| wrap(text, Some(HIT_CHARS))),
            },
            "you": {
                "actor": render_actor(actor),
                "role": principal.role_word(),
                "may_write": may_write,
                "evidence": principal.evidence,
                "write_budget_left": principal.caller.budget.as_ref().map(|budget| budget.remaining()),
            },
            "latest_seq": latest,
            "counts": {
                "events": events,
                "tasks": task_counts,
                "findings": by_status,
                "open_proposals": proposals,
                "open_questions": open_questions,
            },
            "ready_tasks": ready,
            "your_tasks": mine.iter().take(10).map(|task| render_task(task, Some(200))).collect::<Vec<_>>(),
            "your_tasks_total": mine.len(),
            "open_questions": questions.iter().map(|question| json!({
                "id": question.id,
                "at": question.at,
                "actor": question.actor.kind.as_str(),
                "to": question.data.get("to").and_then(Value::as_str).map(|to| wrap(to, None)),
                "body": wrap(&question.body, Some(300)),
            })).collect::<Vec<_>>(),
        });
        // Bounded by construction; this is the backstop.
        while size(&out) > RESULT_BUDGET {
            if out["open_questions"]
                .as_array_mut()
                .and_then(Vec::pop)
                .is_some()
                || out["your_tasks"]
                    .as_array_mut()
                    .and_then(Vec::pop)
                    .is_some()
                || out["ready_tasks"]
                    .as_array_mut()
                    .and_then(Vec::pop)
                    .is_some()
            {
                continue;
            }
            out["investigation"]["target"] = Value::Null;
            break;
        }
        Ok(out)
    }

    async fn read_updates(
        &self,
        principal: &Principal,
        args: &Value,
    ) -> std::result::Result<Value, ToolError> {
        let home = Self::home(principal);
        let viewer = principal.caller.viewer();
        let wait = wait_arg(args)?;
        let latest = self.ledger.latest_seq(viewer, home)?;
        let after = number_arg(args, "after")?
            .unwrap_or_else(|| latest.saturating_sub(u64::from(THREAD_PAGE)));
        let events = if wait.is_zero() {
            self.ledger
                .events_after(viewer, home, after, THREAD_PAGE)
                .await?
        } else {
            self.ledger
                .wait_events(viewer, home, after, THREAD_PAGE, wait)
                .await?
        };
        let timed_out = !wait.is_zero() && events.is_empty();
        let mut rendered: Vec<(u64, Value)> = events
            .iter()
            .map(|event| (event.seq, render_event(event, Some(THREAD_CHARS))))
            .collect();
        let latest = self.ledger.latest_seq(viewer, home)?;
        let page = |rendered: &[(u64, Value)]| {
            let next_after = rendered.last().map_or(after, |(seq, _)| *seq);
            let mut out = json!({
                "events": rendered.iter().map(|(_, event)| event.clone()).collect::<Vec<_>>(),
                "latest_seq": latest,
                "next_after": next_after,
                "more": next_after < latest,
            });
            if timed_out {
                out["timed_out"] = json!(true);
            }
            out
        };
        while rendered.len() > 1 && size(&page(&rendered)) > RESULT_BUDGET {
            rendered.pop();
        }
        Ok(page(&rendered))
    }

    async fn list_tasks(
        &self,
        principal: &Principal,
        args: &Value,
    ) -> std::result::Result<Value, ToolError> {
        let home = Self::home(principal);
        let wanted = text_arg(args, "state").unwrap_or_else(|| "open".to_owned());
        let state = match wanted.as_str() {
            "open" | "all" => None,
            other => Some(TaskState::parse(other).ok_or_else(|| {
                ToolError::invalid("`state` is open, ready, blocked, claimed, done, failed or all")
            })?),
        };
        let label = labels_arg(args, "label")?;
        let offset =
            usize::try_from(number_arg(args, "offset")?.unwrap_or(0)).unwrap_or(usize::MAX);
        let tasks: Vec<TaskView> = self
            .ledger
            .tasks(principal.caller.viewer(), home)
            .await?
            .into_iter()
            .filter(|task| match (wanted.as_str(), state) {
                ("all", _) => true,
                (_, Some(state)) => task.state == state,
                _ => task.state.is_open(),
            })
            .filter(|task| labels_match(label.as_ref(), task))
            .collect();
        let total = tasks.len();
        let mut out = json!({
            "total": total,
            "tasks": tasks
                .iter()
                .skip(offset)
                .take(THREAD_PAGE as usize)
                .map(|task| render_task(task, Some(HIT_CHARS)))
                .collect::<Vec<_>>(),
        });
        let mut shown = out["tasks"].as_array().map_or(0, Vec::len);
        while shown > 1 && size(&out) > RESULT_BUDGET {
            if let Some(list) = out["tasks"].as_array_mut() {
                list.pop();
            }
            shown -= 1;
        }
        if offset.saturating_add(shown) < total {
            out["next_offset"] = json!(offset + shown);
        }
        Ok(out)
    }

    async fn post(
        &self,
        principal: &Principal,
        args: &Value,
    ) -> std::result::Result<Value, ToolError> {
        let thread = text_arg(args, "thread");
        let kind = match text_arg(args, "kind").as_deref() {
            None if thread.is_some() => EventKind::Reply,
            None | Some("note") => EventKind::Note,
            Some("question") => EventKind::Question,
            Some("reply") => EventKind::Reply,
            Some("hypothesis") => EventKind::Hypothesis,
            Some("observation") => EventKind::Observation,
            Some(_) => {
                return Err(ToolError::invalid(
                    "`kind` is note, question, reply, hypothesis or observation",
                ));
            }
        };
        if kind == EventKind::Reply && thread.is_none() {
            return Err(ToolError::invalid(
                "A reply needs `thread`: the event (or task) it answers",
            ));
        }
        let mut draft = Draft::new(kind, body_arg(args));
        draft.thread = thread;
        if kind == EventKind::Question
            && let Some(to) = text_arg(args, "to")
        {
            draft.data = json!({"to": to});
        }
        let draft = draft_common(draft, args)?;
        let event = self
            .ledger
            .append(&principal.caller, Self::home(principal), draft)
            .await?;
        Ok(written(&event))
    }

    /// `written` plus the task's ID and state now.
    async fn task_written(
        &self,
        principal: &Principal,
        event: &Event,
        task: &str,
    ) -> std::result::Result<Value, ToolError> {
        let view = self
            .ledger
            .task(principal.caller.viewer(), Self::home(principal), task)
            .await?;
        let mut out = written(event);
        out["task"] = json!(view.row.id);
        out["state"] = json!(view.state);
        if view.state == TaskState::Claimed {
            out["lease_until"] = json!(view.row.lease_until);
        }
        Ok(out)
    }

    async fn create_task(
        &self,
        principal: &Principal,
        args: &Value,
    ) -> std::result::Result<Value, ToolError> {
        let title = required(args, "title")?;
        if text_arg(args, "body").is_none() {
            return Err(ToolError::invalid(
                "`body` is required: the task's instructions",
            ));
        }
        let mut data = json!({"title": title});
        if let Some(labels) = labels_arg(args, "labels")? {
            data["labels"] = json!(labels);
        }
        match args.get("depends_on") {
            None | Some(Value::Null) => {}
            Some(Value::Array(items)) => {
                let ids = items
                    .iter()
                    .map(|item| item.as_str().map(str::to_owned))
                    .collect::<Option<Vec<String>>>()
                    .ok_or_else(|| ToolError::invalid("`depends_on` is a list of task IDs"))?;
                data["depends_on"] = json!(ids);
            }
            Some(_) => return Err(ToolError::invalid("`depends_on` is a list of task IDs")),
        }
        let draft = draft_common(
            Draft::new(EventKind::TaskCreated, body_arg(args)).with_data(data),
            args,
        )?;
        let event = self
            .ledger
            .append(&principal.caller, Self::home(principal), draft)
            .await?;
        let id = event.id.clone();
        self.task_written(principal, &event, &id).await
    }

    /// Append one claim (or renewal) and answer with the task in full.
    async fn claim_one(
        &self,
        principal: &Principal,
        task: &str,
        lease: Option<u64>,
        renew: bool,
    ) -> Result<Value> {
        let home = Self::home(principal);
        let viewer = principal.caller.viewer();
        let mut data = json!({"task": task});
        if let Some(lease) = lease {
            data["lease_seconds"] = json!(lease);
        }
        if renew {
            data["renew"] = json!(true);
        }
        let event = self
            .ledger
            .append(
                &principal.caller,
                home,
                Draft::new(EventKind::TaskClaimed, "").with_data(data),
            )
            .await?;
        let created = self.ledger.read_event(viewer, task).await?;
        let view = self.ledger.task(viewer, home, task).await?;
        let mut out = written(&event);
        out["claimed"] = json!(true);
        out["renewal"] = event.data.get("renewal").cloned().unwrap_or(json!(false));
        out["lease_until"] = event
            .data
            .get("lease_until")
            .cloned()
            .unwrap_or(Value::Null);
        out["state"] = json!(view.state);
        let mut rendered = render_task(&view, None);
        rendered["body"] = wrap(&created.body, None);
        out["task"] = rendered;
        Ok(out)
    }

    async fn claim_task(
        &self,
        principal: &Principal,
        args: &Value,
    ) -> std::result::Result<Value, ToolError> {
        let home = Self::home(principal);
        let viewer = principal.caller.viewer();
        let task = text_arg(args, "task");
        let label = labels_arg(args, "label")?;
        let lease = lease_arg(args)?;
        let wait = wait_arg(args)?;
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            let seen = self.ledger.latest_seq(viewer, home)?;
            let mut wake = None;
            if let Some(task) = &task {
                match self.claim_one(principal, task, lease, false).await {
                    Ok(out) => return Ok(out),
                    Err(LedgerError::Conflict(message))
                        if tokio::time::Instant::now() < deadline =>
                    {
                        let _ = message;
                        if let Ok(view) = self.ledger.task(viewer, home, task).await {
                            wake = self.lease_ends(&view);
                        }
                    }
                    Err(error) => return Err(error.into()),
                }
            } else {
                let tasks = self.ledger.tasks(viewer, home).await?;
                let matching: Vec<&TaskView> = tasks
                    .iter()
                    .filter(|view| labels_match(label.as_ref(), view))
                    .collect();
                for view in matching
                    .iter()
                    .filter(|view| view.state == TaskState::Ready)
                {
                    match self.claim_one(principal, &view.row.id, lease, false).await {
                        Ok(out) => return Ok(out),
                        // Taken (or blocked) since the list was read: next.
                        Err(LedgerError::Conflict(_)) => {}
                        Err(error) => return Err(error.into()),
                    }
                }
                wake = matching
                    .iter()
                    .filter_map(|view| self.lease_ends(view))
                    .min();
                if tokio::time::Instant::now() >= deadline {
                    let mut out = json!({
                        "claimed": false,
                        "reason": if label.is_some() { "no_ready_task_matching_label" } else { "no_ready_task" },
                        "latest_seq": self.ledger.latest_seq(viewer, home)?,
                    });
                    if !wait.is_zero() {
                        out["timed_out"] = json!(true);
                    }
                    return Ok(out);
                }
            }
            let until = wake.map_or(deadline, |wake| wake.min(deadline));
            self.ledger.wait_change(viewer, home, seen, until).await?;
        }
    }

    async fn renew_task(
        &self,
        principal: &Principal,
        args: &Value,
    ) -> std::result::Result<Value, ToolError> {
        let task = required(args, "task")?;
        let lease = lease_arg(args)?;
        Ok(self.claim_one(principal, &task, lease, true).await?)
    }

    async fn complete_task(
        &self,
        principal: &Principal,
        args: &Value,
    ) -> std::result::Result<Value, ToolError> {
        let task = required(args, "task")?;
        if text_arg(args, "body").is_none() {
            return Err(ToolError::invalid("`body` is required: the task's result"));
        }
        let outcome = match text_arg(args, "outcome").as_deref() {
            None | Some("done") => TaskOutcome::Done,
            Some("failed") => TaskOutcome::Failed,
            Some(_) => return Err(ToolError::invalid("`outcome` is done or failed")),
        };
        let draft = draft_common(
            Draft::new(EventKind::TaskCompleted, body_arg(args))
                .with_data(json!({"task": task, "outcome": outcome})),
            args,
        )?;
        let event = self
            .ledger
            .append(&principal.caller, Self::home(principal), draft)
            .await?;
        let mut out = self.task_written(principal, &event, &task).await?;
        out["outcome"] = json!(outcome);
        Ok(out)
    }

    async fn release_task(
        &self,
        principal: &Principal,
        args: &Value,
    ) -> std::result::Result<Value, ToolError> {
        let task = required(args, "task")?;
        let mut draft =
            Draft::new(EventKind::TaskReleased, body_arg(args)).with_data(json!({"task": task}));
        // Not advertised; the run bridge adds one to every write it retries.
        draft.idempotency_key = text_arg(args, "idempotency_key");
        let event = self
            .ledger
            .append(&principal.caller, Self::home(principal), draft)
            .await?;
        self.task_written(principal, &event, &task).await
    }

    async fn finding_action(
        &self,
        principal: &Principal,
        args: &Value,
        action: &str,
    ) -> std::result::Result<Value, ToolError> {
        if action != "create" && args.get("refs").is_none_or(Value::is_null) {
            return Err(ToolError::invalid(
                "`refs` is required: at least one ref to the evidence",
            ));
        }
        let body = args
            .get("body")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let draft = match action {
            "create" => {
                let run_id = match (text_arg(args, "run_id"), &principal.kind) {
                    (Some(run), _) => run,
                    (None, PrincipalKind::Run { run_id }) => run_id.clone(),
                    (None, _) => return Err(ToolError::invalid("`run_id` is required")),
                };
                Draft::new(EventKind::FindingCreated, body).with_data(json!({
                    "run_id": run_id,
                    "native_id": required(args, "native_id")?,
                    "title": required(args, "title")?,
                }))
            }
            "evidence" => Draft::new(EventKind::FindingEvidence, body)
                .with_data(json!({"finding": required(args, "finding")?})),
            "propose" => {
                let status = required(args, "status")?;
                let status = FindingStatus::parse(&status)
                    .ok_or_else(|| ToolError::invalid("Unknown status"))?;
                Draft::new(EventKind::FindingStatusProposed, body)
                    .with_data(json!({"finding": required(args, "finding")?, "status": status}))
            }
            _ => return Err(ToolError::invalid("action is create, evidence or propose")),
        };
        let draft = draft_common(draft, args)?;
        let event = self
            .ledger
            .append(&principal.caller, Self::home(principal), draft)
            .await?;
        Ok(written(&event))
    }
}

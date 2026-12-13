//! Attached agents (reviewers and analysts) and event provenance.
//!
//! An attachment lives in the ledger: `agent_attached` (role, evidence
//! flag, expiry, the user who attached it) and `agent_detached`. Swarm
//! decides whether a call may arrive; the ledger decides what it may do,
//! from its own events, so an attachment survives a VM replacement.

use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;
use serde_json::json;

use crate::error::{LedgerError, Result};
use crate::ids::{EventId, plain};
use crate::index::{LinkRow, decode, link_row};
use crate::ledger::Ledger;
use crate::model::{ActorKind, Draft, Event, EventKind, RefKind};
use crate::viewer::{ATTACHMENT_WRITE_BUDGET, Caller, Viewer, WriteBudget};
use dyson_common::cyber_ledger::AttachedRole;

/// Default attachment lifetime.
pub const ATTACHMENT_DEFAULT: Duration = Duration::from_hours(24);
/// Longest attachment lifetime.
pub const ATTACHMENT_MAX: Duration = Duration::from_hours(168);

/// What the operator chose when attaching a box.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachRequest {
    /// Swarm's attachment ID.
    pub attachment_id: String,
    /// The role Swarm sent: what the attached agent may write.
    pub role: AttachedRole,
    /// Whether the reviewer may read report excerpts. Defaults to off.
    pub evidence: bool,
    /// What the operator typed, or what Swarm knows about the box:
    /// declared, not verified.
    pub label: Option<String>,
    pub lifetime: Duration,
}

/// An attachment in force.
#[derive(Debug, Clone)]
pub struct Attachment {
    pub attachment_id: String,
    pub investigation: String,
    pub user_id: String,
    /// As recorded in `agent_attached`, unless [`Attachment::narrowed`].
    pub role: AttachedRole,
    pub evidence: bool,
    pub label: Option<String>,
    pub expires_at: String,
    pub budget: Arc<WriteBudget>,
}

impl Attachment {
    /// The writer this attachment acts as.
    pub fn caller(&self) -> Result<Caller> {
        Caller::attached_as(
            &self.user_id,
            &self.attachment_id,
            &self.investigation,
            self.role,
            self.budget.clone(),
        )
    }

    /// The stricter of this attachment and what Swarm stamped on the call
    /// (its own row): the weaker role, and evidence only if both allow it.
    /// So a ledger event forged in the VM cannot widen what is served.
    #[must_use]
    pub fn narrowed(mut self, role: AttachedRole, evidence: bool) -> Self {
        self.role = self.role.stricter(role);
        self.evidence = self.evidence && evidence;
        self
    }
}

/// An attachment as its investigation's events record it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AttachmentView {
    pub attachment_id: String,
    pub role: String,
    pub evidence: bool,
    /// Declared, not verified.
    pub label: Option<String>,
    pub expires_at: String,
    pub attached_event: String,
    pub attached_at: String,
    pub attached_by: Option<String>,
    pub detached_event: Option<String>,
    pub detached_at: Option<String>,
    /// `live`, `expired` or `detached`.
    pub state: String,
    pub live: bool,
}

/// One event and where it came from.
#[derive(Debug, Clone, Serialize)]
pub struct Provenance {
    pub event: Event,
    /// The thread's first event, when this one is a reply in it.
    pub thread_root: Option<Event>,
    /// Events this one cites that the viewer may read.
    pub cited: Vec<Event>,
    /// Up to 20 newest events the viewer may read that cite this one.
    pub cited_by: Vec<String>,
    /// For an alias or relation event: the link's state in force.
    pub link: Option<LinkRow>,
}

impl Ledger {
    /// Record `agent_attached` (operator only, in one of their own
    /// investigations: another user's is not found).
    pub async fn attach(
        &self,
        operator: &Caller,
        investigation: &str,
        request: AttachRequest,
    ) -> Result<Event> {
        if operator.actor.kind != ActorKind::Operator {
            return Err(LedgerError::forbidden("Only the operator attaches agents"));
        }
        if request.lifetime.is_zero() || request.lifetime > ATTACHMENT_MAX {
            return Err(LedgerError::invalid("An attachment lasts up to 7 days"));
        }
        if !plain(&request.attachment_id, 128) {
            return Err(LedgerError::invalid("Invalid attachment ID"));
        }
        self.visible(&operator.viewer, investigation)?;
        if self
            .attachment_events(&operator.viewer, &request.attachment_id)
            .await?
            .iter()
            .any(|event| event.kind == EventKind::AgentAttached)
        {
            return Err(LedgerError::Conflict(
                "That attachment already exists".into(),
            ));
        }
        let expires = chrono::Utc::now()
            + chrono::Duration::from_std(request.lifetime)
                .map_err(|_| LedgerError::invalid("Invalid lifetime"))?;
        let expires_at = expires.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let draft = Draft::new(EventKind::AgentAttached, "").with_data(json!({
            "attachment_id": request.attachment_id,
            "role": request.role.as_str(),
            "evidence": request.evidence,
            "label": request.label,
            "expires_at": expires_at,
        }));
        self.append(operator, investigation, draft).await
    }

    /// Record `agent_detached` (operator only).
    pub async fn detach(
        &self,
        operator: &Caller,
        investigation: &str,
        attachment_id: &str,
    ) -> Result<Event> {
        let attached = self
            .attachment_events(&operator.viewer, attachment_id)
            .await?
            .into_iter()
            .find(|event| event.kind == EventKind::AgentAttached)
            .filter(|event| event.investigation() == investigation)
            .ok_or(LedgerError::NotFound)?;
        let draft = Draft::new(EventKind::AgentDetached, "")
            .with_data(json!({"attachment_id": attachment_id}))
            .in_thread(attached.id);
        self.append(operator, investigation, draft).await
    }

    /// Attachment events of one user, oldest first.
    async fn attachment_events(&self, viewer: &Viewer, attachment_id: &str) -> Result<Vec<Event>> {
        let readable: Vec<String> = self
            .readable(viewer)
            .into_iter()
            .map(|inv| inv.id.clone())
            .collect();
        let lines: Vec<String> = sqlx::query_scalar(
            "SELECT line FROM events WHERE user_key = ? AND inv IN (SELECT value FROM json_each(?))
               AND kind IN ('agent_attached', 'agent_detached')
               AND json_extract(line, '$.data.attachment_id') = ? ORDER BY at, seq",
        )
        .bind(viewer.user_key())
        .bind(serde_json::to_string(&readable)?)
        .bind(attachment_id)
        .fetch_all(&self.index.pool)
        .await?;
        lines.iter().map(|line| decode(line)).collect()
    }

    /// The attachment Swarm named for this user, if it is attached, not
    /// detached and not expired. Anything else is not found.
    pub async fn attachment(&self, user_id: &str, attachment_id: &str) -> Result<Attachment> {
        let viewer = Viewer::operator(user_id)?;
        let events = self.attachment_events(&viewer, attachment_id).await?;
        let attached = events
            .iter()
            .find(|event| event.kind == EventKind::AgentAttached)
            .ok_or(LedgerError::NotFound)?;
        if events
            .iter()
            .any(|event| event.kind == EventKind::AgentDetached)
        {
            return Err(LedgerError::NotFound);
        }
        let expires_at = attached.data["expires_at"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let expired = chrono::DateTime::parse_from_rfc3339(&expires_at)
            .map_or(true, |at| at <= chrono::Utc::now());
        let role = attached.data["role"].as_str().and_then(AttachedRole::parse);
        let (false, Some(role)) = (expired, role) else {
            return Err(LedgerError::NotFound);
        };
        let investigation = attached.investigation().to_owned();
        let budget = {
            let existing = self
                .attachment_budgets
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(attachment_id)
                .cloned();
            match existing {
                Some(budget) => budget,
                None => {
                    let used: i64 = sqlx::query_scalar(&format!(
                        "SELECT COUNT(*) FROM events WHERE user_key = ? AND inv = ?
                           AND actor_kind = 'attached'
                           AND json_extract(line, '$.actor.attachment_id') = ? AND {}",
                        crate::write::UNCHARGED_SQL
                    ))
                    .bind(viewer.user_key())
                    .bind(&investigation)
                    .bind(attachment_id)
                    .fetch_one(&self.index.pool)
                    .await?;
                    let budget = WriteBudget::with_used(
                        ATTACHMENT_WRITE_BUDGET,
                        u32::try_from(used).unwrap_or(u32::MAX),
                    );
                    self.attachment_budgets
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .entry(attachment_id.to_owned())
                        .or_insert(budget)
                        .clone()
                }
            }
        };
        Ok(Attachment {
            attachment_id: attachment_id.to_owned(),
            investigation,
            user_id: user_id.to_owned(),
            role,
            evidence: attached.data["evidence"].as_bool().unwrap_or(false),
            label: attached.data["label"].as_str().map(str::to_owned),
            expires_at,
            budget,
        })
    }

    /// The attachments of one investigation the viewer may read, from its
    /// `agent_attached` / `agent_detached` events, in attach order.
    pub async fn attachments(
        &self,
        viewer: &Viewer,
        investigation: &str,
    ) -> Result<Vec<AttachmentView>> {
        let inv = self.visible(viewer, investigation)?;
        let events = self
            .index
            .of_kinds(
                &inv.user_key,
                &inv.id,
                &[EventKind::AgentAttached, EventKind::AgentDetached],
            )
            .await?;
        let now = chrono::Utc::now();
        let mut views: Vec<AttachmentView> = Vec::new();
        for event in events {
            let Some(id) = event
                .data
                .get("attachment_id")
                .and_then(serde_json::Value::as_str)
            else {
                continue;
            };
            match event.kind {
                EventKind::AgentAttached => {
                    let expires_at = event.data["expires_at"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned();
                    let live =
                        chrono::DateTime::parse_from_rfc3339(&expires_at).is_ok_and(|at| at > now);
                    views.push(AttachmentView {
                        attachment_id: id.to_owned(),
                        role: event.data["role"].as_str().unwrap_or_default().to_owned(),
                        evidence: event.data["evidence"].as_bool().unwrap_or(false),
                        label: event.data["label"].as_str().map(str::to_owned),
                        expires_at,
                        attached_event: event.id.clone(),
                        attached_at: event.at.clone(),
                        attached_by: event.actor.user_id.clone(),
                        detached_event: None,
                        detached_at: None,
                        state: if live { "live" } else { "expired" }.into(),
                        live,
                    });
                }
                EventKind::AgentDetached => {
                    if let Some(view) = views.iter_mut().find(|view| view.attachment_id == id)
                        && view.detached_event.is_none()
                    {
                        view.detached_event = Some(event.id.clone());
                        view.detached_at = Some(event.at.clone());
                        view.state = "detached".into();
                        view.live = false;
                    }
                }
                _ => {}
            }
        }
        Ok(views)
    }

    /// One event with its provenance: thread root, the events it cites
    /// and those citing it, all within the viewer's read set.
    pub async fn provenance(&self, viewer: &Viewer, event_id: &str) -> Result<Provenance> {
        let event = self.read_event(viewer, event_id).await?;
        let readable = |id: &str| -> Option<String> {
            let parsed: EventId = id.parse().ok()?;
            self.visible(viewer, &parsed.investigation)
                .ok()
                .map(|inv| inv.user_key.clone())
        };
        let thread_root = if event.thread_id == event.id {
            None
        } else {
            match readable(&event.thread_id) {
                Some(key) => self.index.event(&key, &event.thread_id).await?,
                None => None,
            }
        };
        let mut cited = Vec::new();
        for reference in &event.refs {
            if !matches!(
                reference.kind,
                RefKind::Event | RefKind::Finding | RefKind::ToolCall | RefKind::Target
            ) {
                continue;
            }
            if let Some(key) = readable(&reference.id)
                && let Some(found) = self.index.event(&key, &reference.id).await?
            {
                cited.push(crate::ledger::redact(viewer, found));
            }
        }
        let ids: Vec<String> = self
            .readable(viewer)
            .into_iter()
            .map(|inv| inv.id.clone())
            .collect();
        let cited_by: Vec<String> = sqlx::query_scalar(
            "SELECT e.id FROM events e WHERE e.user_key = ? AND e.inv IN (SELECT value FROM json_each(?))
               AND EXISTS (SELECT 1 FROM json_each(json_extract(e.line, '$.refs')) r
                           WHERE json_extract(r.value, '$.id') = ?)
             ORDER BY e.at DESC, e.seq DESC LIMIT 20",
        )
        .bind(viewer.user_key())
        .bind(serde_json::to_string(&ids)?)
        .bind(&event.id)
        .fetch_all(&self.index.pool)
        .await?;
        let link = if matches!(
            event.kind,
            EventKind::TargetAlias | EventKind::TargetRelation
        ) {
            let row = sqlx::query(
                "SELECT * FROM links WHERE user_key = ? AND inv = ?
                   AND (first_event = ? OR state_event = ?) LIMIT 1",
            )
            .bind(viewer.user_key())
            .bind(event.investigation())
            .bind(&event.id)
            .bind(&event.id)
            .fetch_optional(&self.index.pool)
            .await?;
            row.as_ref().and_then(link_row)
        } else {
            None
        };
        Ok(Provenance {
            event,
            thread_root,
            cited,
            cited_by,
            link,
        })
    }
}

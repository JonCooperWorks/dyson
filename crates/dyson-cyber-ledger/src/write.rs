//! Every write: investigations, appends (single and batched), recovery
//! events, refused uploads and deletion.
//!
//! An append runs under the investigation's writer lock, which holds the
//! last `seq` and line hash in memory. The server sets every authority
//! field; each draft is authorised ([`crate::authz::may_write`]), checked
//! for idempotency and `source_key`, validated per kind, its refs resolved,
//! and only then charged to the budget and quotas. Lines are appended,
//! fsynced once per batch, the file's mtime moved strictly forward, then the
//! index is updated and waiters are woken.

use std::collections::BTreeSet;
use std::fs;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::authz::{LinkState, may_write_as};
use crate::error::{LedgerError, QuotaScope, Result};
use crate::findings::FindingStatus;
use crate::ids::{EventId, new_id, now, plain, sha256_hex, valid_id};
use crate::ledger::{Inv, Ledger, Manifest, RestoreSignal, Writer, write_atomically};
use crate::model::{
    Actor, ActorKind, Draft, Event, EventKind, MAX_BODY, MAX_LINE, MAX_REFS, Ref, RefKind, SCHEMA,
    Taint, valid_harness,
};
use crate::segment::{self, Active, genesis, segment_name};
use crate::targets::{Relation, TargetKey, TargetType, normalise, product_value};
use crate::tasks::TaskCheck;
use crate::viewer::Caller;
use dyson_common::cyber_ledger::{AttachedRole, RUN_REQUEST_INSTRUCTION_MAX};

/// What the operator gives when creating an investigation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NewInvestigation {
    pub title: String,
    pub target_description: String,
    pub program: Option<String>,
}

pub(crate) enum Prepared {
    /// A retried write: the first event, returned as is.
    Existing(Event),
    New(String, Event),
}

fn data_of<T: for<'de> Deserialize<'de>>(data: &Value, kind: EventKind) -> Result<T> {
    let data = if data.is_null() {
        json!({})
    } else {
        data.clone()
    };
    serde_json::from_value(data)
        .map_err(|error| LedgerError::invalid(format!("Invalid {kind} data: {error}")))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct QuestionData {
    #[serde(default)]
    to: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FindingCreatedData {
    run_id: String,
    native_id: String,
    title: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FindingData {
    finding: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FindingStatusData {
    finding: String,
    status: FindingStatus,
}

#[derive(Deserialize, serde::Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Verdict {
    Agree,
    Disagree,
    NeedsEvidence,
    DuplicateSuspected,
    Severity,
}

#[derive(Deserialize, serde::Serialize, Clone, Copy)]
#[serde(rename_all = "snake_case")]
enum Severity {
    Info,
    Low,
    Medium,
    High,
    Critical,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReviewData {
    finding: String,
    verdict: Verdict,
    #[serde(default)]
    severity: Option<Severity>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RunLinkedData {
    run_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionLinkedData {
    session_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ScanLinkedData {
    run_id: String,
    scan_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TargetCreatedData {
    #[serde(rename = "type")]
    kind: TargetType,
    value: String,
    #[serde(default)]
    vendor: Option<String>,
    #[serde(default)]
    display: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AliasData {
    target: String,
    alias: String,
    state: LinkState,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RelationData {
    relation: Relation,
    from: String,
    to: String,
    state: LinkState,
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    run_id: Option<String>,
}

#[derive(Deserialize, serde::Serialize, Clone, Copy)]
#[serde(rename_all = "snake_case")]
enum ToolStatus {
    Ok,
    Error,
    Refused,
    AwaitingApproval,
    Interrupted,
    Unpaired,
}

#[derive(Deserialize, serde::Serialize, Clone, Copy)]
#[serde(rename_all = "snake_case")]
enum ContentState {
    Summarised,
    Withheld,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ToolCallData {
    source: String,
    #[serde(default)]
    run_id: Option<String>,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    scan_id: Option<String>,
    /// The harness's own conversation (Strix agent session, Mantis
    /// `app/user/session`): part of the call's identity.
    #[serde(default)]
    native_session: Option<String>,
    call_id: String,
    tool: String,
    status: ToolStatus,
    #[serde(default)]
    call_at: Option<String>,
    #[serde(default)]
    result_at: Option<String>,
    #[serde(default)]
    arguments: Map<String, Value>,
    #[serde(default)]
    result_excerpt: Option<String>,
    #[serde(default)]
    result_size: Option<u64>,
    #[serde(default)]
    result_sha256: Option<String>,
    content_state: ContentState,
    #[serde(default)]
    withheld_reason: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AttachedData {
    attachment_id: String,
    role: String,
    evidence: bool,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    expires_at: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RunRequestData {
    harness: String,
    target: String,
    #[serde(default)]
    mode: Option<String>,
    needs_engagement: bool,
    #[serde(default)]
    target_host: Option<String>,
}

/// What the operator decided about a run request.
#[derive(Debug, Deserialize, serde::Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Decision {
    Approved,
    Rejected,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RunRequestDecidedData {
    request: String,
    decision: Decision,
    #[serde(default)]
    run_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DetachedData {
    attachment_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadGrantedData {
    run_id: String,
    investigations: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CaptureGapData {
    #[serde(default)]
    source: Option<String>,
    reason: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InvestigationData {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    target_description: Option<String>,
    #[serde(default)]
    program: Option<String>,
}

fn text_ok(value: &str, max: usize, what: &str) -> Result<()> {
    if plain(value, max) {
        Ok(())
    } else {
        Err(LedgerError::invalid(format!(
            "{what} must be 1 to {max} bytes of plain text"
        )))
    }
}

fn optional_text(value: Option<&String>, max: usize, what: &str) -> Result<()> {
    value.map_or(Ok(()), |value| text_ok(value, max, what))
}

/// Free text (newlines allowed) up to `max` bytes.
fn prose_ok(value: &str, max: usize, what: &str) -> Result<()> {
    if value.len() > max {
        return Err(LedgerError::TooLarge(format!("{what} is over {max} bytes")));
    }
    if value
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\n' | '\t' | '\r'))
    {
        return Err(LedgerError::invalid(format!(
            "{what} contains control characters"
        )));
    }
    Ok(())
}

fn cut(value: &str, chars: usize) -> String {
    value.chars().take(chars).collect()
}

/// What [`write_lines`] did: the segment left open, the next segment
/// number, the lines written (with their sizes), the segments touched
/// (`name, len, sha256`) and the error that stopped it, if any.
struct Outcome {
    active: Option<Active>,
    next_number: u64,
    written: Vec<(String, Event, u64)>,
    segments: Vec<(String, u64, String)>,
    failure: Option<std::io::Error>,
}

/// Append `lines` to the investigation's segments in `dir` (blocking):
/// rotate at `rotate` bytes, fsync and move the mtime forward once at the
/// end. A partial line closes its segment for good.
fn write_lines(
    dir: &std::path::Path,
    mut active: Option<Active>,
    epoch: u64,
    mut next_number: u64,
    rotate: u64,
    lines: Vec<(String, Event)>,
) -> Outcome {
    let mut written = Vec::new();
    let mut segments: Vec<(String, u64, String)> = Vec::new();
    let mut failure = None;
    for (line, event) in lines {
        if active.as_ref().is_none_or(|open| open.len >= rotate) {
            if let Some(mut old) = active.take()
                && let Err(error) = old.sync()
            {
                failure = Some(error);
                break;
            }
            let name = segment_name(epoch, next_number);
            next_number += 1;
            match Active::create(dir, &name) {
                Ok(created) => active = Some(created),
                Err(error) => {
                    failure = Some(error);
                    break;
                }
            }
        }
        let open = active.as_mut().expect("opened above");
        let mut bytes = line.clone().into_bytes();
        bytes.push(b'\n');
        if let Err(error) = open.write(&bytes) {
            // A partial line is a torn tail: never append after it.
            active = None;
            failure = Some(error);
            break;
        }
        if segments
            .last()
            .is_none_or(|(name, _, _)| *name != open.name)
        {
            segments.push((open.name.clone(), 0, String::new()));
        }
        let entry = segments.last_mut().expect("pushed above");
        entry.1 = open.len;
        entry.2 = open.sha256();
        written.push((line, event, bytes.len() as u64));
    }
    if let Some(open) = active.as_mut()
        && let Err(error) = open.sync()
    {
        active = None;
        failure.get_or_insert(error);
    }
    Outcome {
        active,
        next_number,
        written,
        segments,
        failure,
    }
}

fn scan_id_ok(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

/// Whether an event counts against a write budget: everything but a task
/// renewal. The SQL that seeds budgets from the ledger says the same
/// ([`UNCHARGED_SQL`]).
pub(crate) fn charged(event: &Event) -> bool {
    !(event.kind == EventKind::TaskClaimed && event.data.get("renewal") == Some(&Value::Bool(true)))
}

/// [`charged`] as a condition on the index's `events` rows.
pub(crate) const UNCHARGED_SQL: &str =
    "NOT (kind = 'task_claimed' AND json_extract(line, '$.data.renewal') = 1)";

/// The state a draft for an alias or relation sets, for authorisation.
fn link_state(draft: &Draft) -> Option<LinkState> {
    draft
        .data
        .get("state")
        .and_then(|state| serde_json::from_value(state.clone()).ok())
}

impl Ledger {
    /// The gate is open and no replay is running or has run since it
    /// opened (see [`crate::replay`]). Call with the write guard held;
    /// keep the returned guard for the whole write.
    pub(crate) fn writable(&self) -> Result<crate::replay::ReplayGuard> {
        if let crate::ledger::Gate::ReadOnly { reason } = self.gate() {
            return Err(LedgerError::ReadOnly(reason));
        }
        match crate::replay::check(&self.config.state_dir)? {
            crate::replay::Replay::Clear { guard, generation }
                if self.replay_generation().as_deref() == Some(generation.as_str()) =>
            {
                Ok(guard)
            }
            _ => {
                self.replay_seen();
                Err(LedgerError::ReadOnly(crate::replay::REASON.into()))
            }
        }
    }

    /// The investigation a caller may write: visible to it, and its home.
    pub(crate) fn writable_inv(&self, caller: &Caller, id: &str) -> Result<Arc<Inv>> {
        let inv = self.visible(&caller.viewer, id)?;
        if caller.home.as_deref().is_some_and(|home| home != inv.id) {
            return Err(LedgerError::forbidden(
                "Writes go to the capability's own investigation",
            ));
        }
        Ok(inv)
    }

    /// Create an investigation (operator only). Its first event records
    /// the title, target description and program.
    pub async fn create_investigation(
        &self,
        caller: &Caller,
        new: NewInvestigation,
    ) -> Result<crate::ledger::InvestigationView> {
        let _open = self.writes.read().await;
        let _replay = self.writable()?;
        if caller.actor.kind != ActorKind::Operator {
            return Err(LedgerError::forbidden(
                "Only the operator creates investigations",
            ));
        }
        text_ok(&new.title, 256, "The title")?;
        prose_ok(&new.target_description, 2048, "The target description")?;
        optional_text(new.program.as_ref(), 256, "The program")?;
        let _serial = self.create_lock.lock().await;
        let id = new_id();
        let user_id = caller.viewer.user_id().to_owned();
        let dir = self
            .config
            .root
            .join("users")
            .join(caller.viewer.user_key())
            .join("investigations")
            .join(&id);
        fs::create_dir_all(&dir)?;
        let manifest = Manifest {
            id: id.clone(),
            schema: SCHEMA,
            instance_id: self.instance_id().to_owned(),
            user_id,
            created_at: now(),
            deleted_at: None,
        };
        write_atomically(
            &dir,
            "manifest.json",
            &serde_json::to_vec_pretty(&manifest)?,
        )?;
        let verified = segment::verify(&dir, &id)?;
        let inv = Arc::new(Self::build(dir, manifest, &verified));
        {
            let mut writer = inv.writer.lock().await;
            writer.epoch = self.volume_epoch.load(Ordering::SeqCst).max(1);
            writer.ready = true;
        }
        self.insert_inv(inv.clone());
        let mut data = json!({"title": new.title});
        if !new.target_description.is_empty() {
            data["target_description"] = json!(new.target_description);
        }
        if let Some(program) = &new.program {
            data["program"] = json!(program);
        }
        self.append_open(
            caller,
            &id,
            vec![Draft::new(EventKind::InvestigationUpdated, "").with_data(data)],
        )
        .await?;
        self.investigation(&caller.viewer, &id).await
    }

    /// Append one event. A retry with the same `idempotency_key` from the
    /// same actor, or an import with a known `source_key`, returns the
    /// first event.
    pub async fn append(&self, caller: &Caller, id: &str, draft: Draft) -> Result<Event> {
        let mut events = self.append_batch(caller, id, vec![draft]).await?;
        Ok(events.remove(0))
    }

    /// Append several events with one fsync. All are validated first; none
    /// is written unless all are accepted.
    pub async fn append_batch(
        &self,
        caller: &Caller,
        id: &str,
        drafts: Vec<Draft>,
    ) -> Result<Vec<Event>> {
        // Held to the end: a gate that closes meanwhile waits for this
        // write, and a write that starts after it sees the gate closed.
        let _open = self.writes.read().await;
        self.append_open(caller, id, drafts).await
    }

    /// [`Ledger::append_batch`] with the write guard already held.
    async fn append_open(
        &self,
        caller: &Caller,
        id: &str,
        drafts: Vec<Draft>,
    ) -> Result<Vec<Event>> {
        let _replay = self.writable()?;
        if drafts.is_empty() {
            return Ok(Vec::new());
        }
        let inv = self.writable_inv(caller, id)?;
        let mut writer = self.lock_writer(&inv).await?;
        let mut out: Vec<Option<Event>> = Vec::with_capacity(drafts.len());
        let mut new: Vec<(String, Event)> = Vec::new();
        for draft in drafts {
            match self
                .prepare(caller, &inv, &writer, &new, draft, false)
                .await?
            {
                Prepared::Existing(event) => out.push(Some(event)),
                Prepared::New(line, event) => {
                    out.push(None);
                    new.push((line, event));
                }
            }
        }
        if !new.is_empty() {
            // A renewal is not charged: holding work must not spend the
            // budget (DESIGN-NOTES.md).
            let count = new.iter().filter(|(_, event)| charged(event)).count() as u32;
            if let Some(budget) = &caller.budget
                && count > 0
                && !budget.try_take(count)
            {
                return Err(LedgerError::BudgetExhausted);
            }
            if let Err(error) = self.quota(&writer, &new, false) {
                if let Some(budget) = &caller.budget {
                    budget.refund(count);
                }
                if caller.actor.kind == ActorKind::Importer
                    && writer.last_kind != Some(EventKind::CaptureGap)
                {
                    let gap = Draft::new(
                        EventKind::CaptureGap,
                        "The ledger quota was reached; later imports are not recorded.",
                    )
                    .with_data(json!({"source": caller.actor.source, "reason": "quota"}));
                    let prepared = self.prepare(caller, &inv, &writer, &[], gap, false).await?;
                    if let Prepared::New(line, event) = prepared {
                        self.commit(&inv, &mut writer, vec![(line, event)], true)
                            .await?;
                    }
                }
                return Err(error);
            }
            match self.commit(&inv, &mut writer, new.clone(), false).await {
                Ok(()) => {}
                Err(error) => {
                    if let Some(budget) = &caller.budget {
                        budget.refund(count);
                    }
                    return Err(error);
                }
            }
        }
        let mut fresh = new.into_iter().map(|(_, event)| event);
        Ok(out
            .into_iter()
            .map(|event| event.unwrap_or_else(|| fresh.next().expect("one new event per gap")))
            .collect())
    }

    /// The investigation's writer lock, once it may take a write: not
    /// deleted meanwhile, open, and its index current.
    pub(crate) async fn lock_writer<'a>(
        &self,
        inv: &'a Inv,
    ) -> Result<tokio::sync::MutexGuard<'a, Writer>> {
        let mut writer = inv.writer.lock().await;
        // Deleted while this write waited for the lock.
        if inv.deleted.load(Ordering::SeqCst) {
            return Err(LedgerError::NotFound);
        }
        if !writer.ready {
            return Err(LedgerError::ReadOnly(
                "the investigation is not open yet".into(),
            ));
        }
        if writer.index_dirty {
            self.rebuilding.store(true, Ordering::SeqCst);
            let rebuilt = self.reindex(inv).await;
            self.rebuilding.store(false, Ordering::SeqCst);
            rebuilt?;
            writer.index_dirty = false;
        }
        Ok(writer)
    }

    pub(crate) fn quota(
        &self,
        writer: &Writer,
        lines: &[(String, Event)],
        reserve: bool,
    ) -> Result<()> {
        let limits = self.limits();
        let extra = if reserve { limits.reserve_bytes } else { 0 };
        let size: u64 = lines.iter().map(|(line, _)| line.len() as u64 + 1).sum();
        if writer.bytes + size > limits.investigation_bytes + extra {
            return Err(LedgerError::QuotaExceeded(QuotaScope::Investigation));
        }
        if self.root_bytes.load(Ordering::SeqCst) + size > limits.root_bytes + extra {
            return Err(LedgerError::QuotaExceeded(QuotaScope::Root));
        }
        Ok(())
    }

    /// Write lines, fsync, advance mtime, index, notify. Lines written
    /// before an I/O error stay in the history and are indexed.
    pub(crate) async fn commit(
        &self,
        inv: &Inv,
        writer: &mut Writer,
        lines: Vec<(String, Event)>,
        reserve: bool,
    ) -> Result<()> {
        if reserve {
            self.quota(writer, &lines, true)?;
        }
        let rotate = self.limits().segment_bytes;
        // The file work (create, append, fsync, mtime) runs on a blocking
        // thread; the writer lock is held across it, so order is kept.
        let dir = inv.dir.clone();
        let (epoch, next_number, active) = (writer.epoch, writer.next_number, writer.active.take());
        let outcome = tokio::task::spawn_blocking(move || {
            write_lines(&dir, active, epoch, next_number, rotate, lines)
        })
        .await
        .map_err(|_| LedgerError::Io(std::io::Error::other("the segment write task failed")))?;
        writer.active = outcome.active;
        writer.next_number = outcome.next_number;
        for (line, event, size) in &outcome.written {
            writer.bytes += size;
            self.root_bytes.fetch_add(*size, Ordering::SeqCst);
            writer.last_seq = event.seq;
            writer.last_hash = sha256_hex(line.as_bytes());
            writer.last_kind = Some(event.kind);
        }
        let written: Vec<(String, Event)> = outcome
            .written
            .into_iter()
            .map(|(line, event, _)| (line, event))
            .collect();
        let segments = outcome.segments;
        let failure = outcome.failure;
        if !written.is_empty() {
            if let Err(error) = self
                .index
                .append(&inv.user_key, &inv.id, &written, &segments)
                .await
            {
                tracing::warn!(%error, investigation = %inv.id, "ledger index update failed; rebuilding before the next write");
                writer.index_dirty = true;
            }
            inv.seq.send_replace(writer.last_seq);
        }
        match failure {
            Some(error) => Err(error.into()),
            None => Ok(()),
        }
    }

    async fn reindex(&self, inv: &Inv) -> Result<()> {
        let (dir, id) = (inv.dir.clone(), inv.id.clone());
        let verified = tokio::task::spawn_blocking(move || segment::verify(&dir, &id))
            .await
            .map_err(|_| LedgerError::Io(std::io::Error::other("verification task failed")))??;
        self.index
            .replace(
                &inv.user_key,
                &inv.id,
                &verified.history,
                &verified.segments,
            )
            .await
    }

    /// An event this investigation's writer may cite: in the batch being
    /// prepared, or in the index under the caller's user.
    pub(crate) async fn find(
        &self,
        inv: &Inv,
        batch: &[(String, Event)],
        id: &str,
    ) -> Result<Option<Event>> {
        if let Some((_, event)) = batch.iter().find(|(_, event)| event.id == id) {
            return Ok(Some(event.clone()));
        }
        self.index.event(&inv.user_key, id).await
    }

    /// An event in this investigation (refs to others are checked by
    /// [`Ledger::check_ref`]).
    pub(crate) async fn local_event(
        &self,
        inv: &Inv,
        batch: &[(String, Event)],
        id: &str,
        kind: EventKind,
        what: &str,
    ) -> Result<Event> {
        self.find(inv, batch, id)
            .await?
            .filter(|event| event.investigation() == inv.id && event.kind == kind)
            .ok_or_else(|| LedgerError::invalid(format!("Unknown {what}")))
    }

    async fn target_key(
        &self,
        inv: &Inv,
        batch: &[(String, Event)],
        id: &str,
    ) -> Result<TargetKey> {
        let event = self
            .local_event(inv, batch, id, EventKind::TargetCreated, "target")
            .await?;
        let kind = event
            .data
            .get("type")
            .and_then(Value::as_str)
            .and_then(TargetType::parse);
        let value = event.data.get("value").and_then(Value::as_str);
        match (kind, value) {
            (Some(kind), Some(value)) => Ok(TargetKey::new(kind, value)),
            _ => Err(LedgerError::invalid("Unknown target")),
        }
    }

    /// A run this investigation's user may cite: theirs, or an older run
    /// with no user recorded.
    fn run_ok(&self, inv: &Inv, run_id: &str) -> Result<crate::findings::RunFact> {
        if !valid_id(run_id) {
            return Err(LedgerError::invalid("Unknown run"));
        }
        self.facts()
            .run(run_id)
            .filter(|fact| {
                fact.user_id
                    .as_deref()
                    .is_none_or(|user| user == inv.user_id)
            })
            .ok_or_else(|| LedgerError::invalid("Unknown run"))
    }

    /// A run `caller` may cite in `inv`: [`Ledger::run_ok`], and for anyone
    /// but the operator, filed in an investigation the caller may read. An
    /// unfiled run, or one with no user, is the operator's to cite alone.
    fn run_citable(
        &self,
        caller: &Caller,
        inv: &Inv,
        run_id: &str,
    ) -> Result<crate::findings::RunFact> {
        let fact = self.run_ok(inv, run_id)?;
        if caller.viewer.is_operator() || self.fact_readable(&caller.viewer, &fact) {
            Ok(fact)
        } else {
            Err(LedgerError::invalid("Unknown run"))
        }
    }

    fn fact_readable(
        &self,
        viewer: &crate::viewer::Viewer,
        fact: &crate::findings::RunFact,
    ) -> bool {
        if fact
            .user_id
            .as_deref()
            .is_some_and(|user| user != viewer.user_id())
        {
            return false;
        }
        if !viewer.is_operator() && fact.user_id.is_none() {
            return false;
        }
        match &fact.investigation {
            Some(investigation) => self.visible(viewer, investigation).is_ok(),
            None => viewer.is_operator(),
        }
    }

    /// Whether `viewer` may see a run's evidence (its reports, its tool
    /// calls' sources): the operator, for a run of theirs (or with no user)
    /// that is unfiled or filed in one of their investigations; anyone
    /// else, for a run filed in an investigation they may read.
    pub fn run_readable(&self, viewer: &crate::viewer::Viewer, run_id: &str) -> bool {
        valid_id(run_id)
            && self
                .facts()
                .run(run_id)
                .is_some_and(|fact| self.fact_readable(viewer, &fact))
    }

    /// Whether `viewer` may see a parent-agent session's own record: theirs
    /// (or with no user), unfiled or filed in an investigation they may read.
    pub fn session_readable(&self, viewer: &crate::viewer::Viewer, session_id: &str) -> bool {
        valid_id(session_id)
            && self.facts().session(session_id).is_some_and(|fact| {
                fact.user_id
                    .as_deref()
                    .is_none_or(|user| user == viewer.user_id())
                    && match &fact.investigation {
                        Some(investigation) => self.visible(viewer, investigation).is_ok(),
                        None => viewer.is_operator(),
                    }
            })
    }

    fn session_ok(&self, inv: &Inv, session_id: &str) -> Result<()> {
        if !valid_id(session_id) {
            return Err(LedgerError::invalid("Unknown session"));
        }
        self.facts()
            .session(session_id)
            .filter(|fact| {
                fact.user_id
                    .as_deref()
                    .is_none_or(|user| user == inv.user_id)
            })
            .map(|_| ())
            .ok_or_else(|| LedgerError::invalid("Unknown session"))
    }

    /// Resolve one ref. Every referenced ID is checked; a ref to another
    /// investigation is accepted only from the operator, and only to one
    /// of their own.
    async fn check_ref(
        &self,
        caller: &Caller,
        inv: &Inv,
        batch: &[(String, Event)],
        reference: &Ref,
    ) -> Result<()> {
        for (value, what) in [
            (&reference.version, "A version"),
            (&reference.branch, "A branch"),
            (&reference.commit, "A commit"),
        ] {
            if value.is_some() && reference.kind != RefKind::Target {
                return Err(LedgerError::invalid(
                    "Only a target ref carries a version, branch or commit",
                ));
            }
            optional_text(value.as_ref(), 128, what)?;
        }
        if reference.name.is_some() && reference.kind != RefKind::Report {
            return Err(LedgerError::invalid("Only a report ref has a name"));
        }
        if reference.run_id.is_some() && reference.kind != RefKind::Scan {
            return Err(LedgerError::invalid("Only a scan ref has a run_id"));
        }
        match reference.kind {
            RefKind::Run => {
                self.run_citable(caller, inv, &reference.id)?;
            }
            RefKind::Session => {
                self.session_ok(inv, &reference.id)?;
                if !caller.viewer.is_operator()
                    && !self.session_readable(&caller.viewer, &reference.id)
                {
                    return Err(LedgerError::invalid("Unknown session"));
                }
            }
            RefKind::Report => {
                self.run_citable(caller, inv, &reference.id)?;
                let name = reference.name.as_deref().unwrap_or_default();
                if !plain(name, 255)
                    || name.contains('/')
                    || !self.facts().has_report(&reference.id, name)
                {
                    return Err(LedgerError::invalid("Unknown report"));
                }
            }
            RefKind::Scan => {
                self.run_citable(caller, inv, reference.run_id.as_deref().unwrap_or_default())?;
                if !scan_id_ok(&reference.id) {
                    return Err(LedgerError::invalid("Unknown scan"));
                }
            }
            RefKind::Investigation => {
                if !caller.viewer.is_operator() {
                    return Err(LedgerError::forbidden(
                        "Only the operator may refer to another investigation",
                    ));
                }
                self.visible(&caller.viewer, &reference.id)
                    .map_err(|_| LedgerError::invalid("Unknown investigation"))?;
            }
            RefKind::Finding | RefKind::ToolCall | RefKind::Target | RefKind::Event => {
                let parsed: EventId = reference
                    .id
                    .parse()
                    .map_err(|()| LedgerError::invalid("Unknown event"))?;
                if parsed.investigation != inv.id {
                    if !caller.viewer.is_operator() {
                        return Err(LedgerError::forbidden(
                            "Only the operator may refer to another investigation",
                        ));
                    }
                    self.visible(&caller.viewer, &parsed.investigation)
                        .map_err(|_| LedgerError::invalid("Unknown event"))?;
                }
                let wanted = match reference.kind {
                    RefKind::Finding => Some(EventKind::FindingCreated),
                    RefKind::ToolCall => Some(EventKind::ToolCall),
                    RefKind::Target => Some(EventKind::TargetCreated),
                    _ => None,
                };
                let event = self.find(inv, batch, &reference.id).await?;
                let Some(event) =
                    event.filter(|event| wanted.is_none_or(|kind| event.kind == kind))
                else {
                    return Err(LedgerError::invalid("Unknown event"));
                };
                // A tool call cites its source's evidence: a session's call
                // the session's rule, any other the same rule as a run ref.
                if event.kind == EventKind::ToolCall {
                    if let Some(session_id) = event.data.get("session_id").and_then(Value::as_str) {
                        if !self.session_readable(&caller.viewer, session_id) {
                            return Err(LedgerError::invalid("Unknown session"));
                        }
                    } else if let Some(run_id) = event.data.get("run_id").and_then(Value::as_str) {
                        self.run_citable(caller, inv, run_id)?;
                    }
                }
            }
        }
        Ok(())
    }

    /// Authorise, check and build one event. `decision` is set only by
    /// [`Ledger::decide_run_request`], the one path that writes
    /// `run_request_decided`.
    #[allow(clippy::too_many_lines)]
    pub(crate) async fn prepare(
        &self,
        caller: &Caller,
        inv: &Inv,
        writer: &Writer,
        batch: &[(String, Event)],
        mut draft: Draft,
        decision: bool,
    ) -> Result<Prepared> {
        let actor = &caller.actor;
        let kind = draft.kind;
        if kind == EventKind::Recovery {
            return Err(LedgerError::forbidden(
                "Only the ledger writes recovery events",
            ));
        }
        if (kind == EventKind::RunRequestDecided) != decision {
            return Err(LedgerError::forbidden(
                "A run request is decided only through its approve and reject routes",
            ));
        }
        if !may_write_as(&actor.kind, caller.role, kind, link_state(&draft)) {
            return Err(LedgerError::forbidden(format!(
                "A {} actor may not write {kind}",
                actor.kind.as_str()
            )));
        }
        let actor_key = actor.key();
        if let Some(key) = &draft.idempotency_key {
            text_ok(key, 128, "An idempotency key")?;
            let earlier = batch
                .iter()
                .map(|(_, event)| event)
                .find(|event| {
                    event.idempotency_key.as_ref() == Some(key) && event.actor.key() == actor_key
                })
                .cloned();
            if let Some(event) = match earlier {
                Some(event) => Some(event),
                None => self.index.by_idempotency(&inv.id, &actor_key, key).await?,
            } {
                return Ok(Prepared::Existing(event));
            }
        }
        if draft.source_key.is_some() || draft.native_at.is_some() {
            if actor.kind != ActorKind::Importer {
                return Err(LedgerError::forbidden(
                    "Only the importer sets source_key or native_at",
                ));
            }
            optional_text(draft.native_at.as_ref(), 64, "native_at")?;
        }
        if let Some(key) = &draft.source_key {
            text_ok(key, 512, "A source key")?;
            let earlier = batch
                .iter()
                .map(|(_, event)| event)
                .find(|event| event.source_key.as_ref() == Some(key))
                .cloned();
            if let Some(event) = match earlier {
                Some(event) => Some(event),
                None => self.index.by_source_key(&inv.id, key).await?,
            } {
                return Ok(Prepared::Existing(event));
            }
        } else if kind == EventKind::ToolCall {
            return Err(LedgerError::invalid("A tool_call needs a source_key"));
        }
        if draft.body.len() > MAX_BODY {
            return Err(LedgerError::TooLarge(format!(
                "The body is over {MAX_BODY} bytes"
            )));
        }
        prose_ok(&draft.body, MAX_BODY, "The body")?;
        if kind.is_conversation() && draft.body.trim().is_empty() {
            return Err(LedgerError::invalid("The body is empty"));
        }
        if draft.refs.len() > MAX_REFS {
            return Err(LedgerError::TooLarge(format!("At most {MAX_REFS} refs")));
        }
        let mut taint = match actor.kind {
            ActorKind::Operator => Taint::Operator,
            ActorKind::Importer => Taint::Tool,
            ActorKind::Server => Taint::System,
            _ => Taint::Agent,
        };
        match draft.taint {
            None => {}
            Some(Taint::System) if actor.kind != ActorKind::Server => {
                return Err(LedgerError::forbidden("Only the ledger writes system text"));
            }
            Some(Taint::Operator) if actor.kind != ActorKind::Operator => {
                return Err(LedgerError::forbidden(
                    "Only the operator writes operator text",
                ));
            }
            Some(requested) => taint = requested,
        }
        // Tasks: the claim rules, under this lock, before the thread is
        // resolved (a task step goes in its task's thread).
        let task_data = if kind == EventKind::TaskCreated || kind.is_task_step() {
            match self.check_task(caller, inv, batch, &mut draft).await? {
                TaskCheck::Existing(event) => return Ok(Prepared::Existing(*event)),
                TaskCheck::Data(value) => Some(value),
            }
        } else {
            None
        };
        let thread = match &draft.thread {
            Some(id) => {
                let parent = self
                    .find(inv, batch, id)
                    .await?
                    .filter(|event| event.investigation() == inv.id)
                    .ok_or_else(|| LedgerError::invalid("Unknown thread"))?;
                Some(parent.thread_id)
            }
            None if kind == EventKind::Reply => {
                return Err(LedgerError::invalid("A reply needs the event it answers"));
            }
            None => None,
        };
        let data = match task_data {
            Some(data) => data,
            None => {
                self.validate(caller, inv, writer, batch, &mut draft, &mut taint)
                    .await?
            }
        };
        if draft.refs.len() > MAX_REFS {
            return Err(LedgerError::TooLarge(format!("At most {MAX_REFS} refs")));
        }
        for reference in &draft.refs {
            self.check_ref(caller, inv, batch, reference).await?;
        }
        let (seq, prev) = match batch.last() {
            Some((line, event)) => (event.seq + 1, sha256_hex(line.as_bytes())),
            None => (writer.last_seq + 1, writer.last_hash.clone()),
        };
        let id = EventId {
            instance: self.instance_id().to_owned(),
            investigation: inv.id.clone(),
            epoch: writer.epoch,
            seq,
        }
        .to_string();
        let event = Event {
            schema: SCHEMA,
            seq,
            epoch: writer.epoch,
            prev,
            at: now(),
            actor: actor.clone(),
            kind,
            thread_id: thread.unwrap_or_else(|| id.clone()),
            id,
            body: draft.body,
            refs: draft.refs,
            taint,
            idempotency_key: draft.idempotency_key,
            native_at: draft.native_at,
            source_key: draft.source_key,
            data,
        };
        let line = serde_json::to_string(&event)?;
        if line.len() > MAX_LINE {
            return Err(LedgerError::TooLarge(format!(
                "The event is over {MAX_LINE} bytes"
            )));
        }
        Ok(Prepared::New(line, event))
    }

    /// Per-kind checks. Returns the normalised `data` to store; may add
    /// refs (a finding's run) and force taint.
    #[allow(clippy::too_many_lines)]
    #[allow(clippy::cognitive_complexity)]
    async fn validate(
        &self,
        caller: &Caller,
        inv: &Inv,
        writer: &Writer,
        batch: &[(String, Event)],
        draft: &mut Draft,
        taint: &mut Taint,
    ) -> Result<Value> {
        let kind = draft.kind;
        let ensure_ref = |draft: &mut Draft, reference: Ref| {
            if !draft
                .refs
                .iter()
                .any(|r| r.kind == reference.kind && r.id == reference.id)
            {
                draft.refs.push(reference);
            }
        };
        Ok(match kind {
            EventKind::Note | EventKind::Reply | EventKind::Hypothesis | EventKind::Observation => {
                data_of::<Empty>(&draft.data, kind)?;
                Value::Null
            }
            EventKind::Question => {
                let data: QuestionData = data_of(&draft.data, kind)?;
                optional_text(data.to.as_ref(), 64, "The addressee")?;
                data.to.map_or(Value::Null, |to| json!({"to": to}))
            }
            EventKind::Review => {
                let data: ReviewData = data_of(&draft.data, kind)?;
                self.local_event(
                    inv,
                    batch,
                    &data.finding,
                    EventKind::FindingCreated,
                    "finding",
                )
                .await?;
                if (data.verdict == Verdict::Severity) != data.severity.is_some() {
                    return Err(LedgerError::invalid(
                        "A severity review names a severity, and only it does",
                    ));
                }
                ensure_ref(draft, Ref::new(RefKind::Finding, data.finding.clone()));
                json!({"finding": data.finding, "verdict": data.verdict, "severity": data.severity})
            }
            EventKind::FindingCreated => {
                let data: FindingCreatedData = data_of(&draft.data, kind)?;
                let fact = self.run_citable(caller, inv, &data.run_id)?;
                // No squatting another run's finding keys: a run files
                // only its own, the parent agent only its session's runs.
                match &caller.actor.kind {
                    ActorKind::Harness(_)
                        if caller.actor.run_id.as_deref() != Some(data.run_id.as_str()) =>
                    {
                        return Err(LedgerError::forbidden(
                            "A run creates findings only for itself",
                        ));
                    }
                    ActorKind::Glitch
                        if fact.session_id.is_none()
                            || fact.session_id != caller.actor.session_id =>
                    {
                        return Err(LedgerError::forbidden(
                            "The parent agent creates findings only for runs its session started",
                        ));
                    }
                    _ => {}
                }
                text_ok(&data.native_id, 128, "A native finding ID")?;
                text_ok(&data.title, 512, "A finding title")?;
                let duplicate = batch.iter().any(|(_, event)| {
                    event.kind == EventKind::FindingCreated
                        && event.data["run_id"] == data.run_id.as_str()
                        && event.data["native_id"] == data.native_id.as_str()
                }) || self
                    .index
                    .finding_by_key(&inv.user_key, &inv.id, &data.run_id, &data.native_id)
                    .await?
                    .is_some();
                if duplicate {
                    return Err(LedgerError::Conflict(
                        "That run's finding is already on the board".into(),
                    ));
                }
                // The title is copied from the source.
                if caller.actor.kind != ActorKind::Operator {
                    *taint = Taint::Tool;
                }
                ensure_ref(draft, Ref::run(data.run_id.clone()));
                json!({"run_id": data.run_id, "native_id": data.native_id, "title": data.title})
            }
            EventKind::FindingEvidence => {
                let data: FindingData = data_of(&draft.data, kind)?;
                self.local_event(
                    inv,
                    batch,
                    &data.finding,
                    EventKind::FindingCreated,
                    "finding",
                )
                .await?;
                if draft.refs.is_empty() {
                    return Err(LedgerError::invalid("Evidence needs a ref"));
                }
                ensure_ref(draft, Ref::new(RefKind::Finding, data.finding.clone()));
                json!({"finding": data.finding})
            }
            EventKind::FindingStatusProposed | EventKind::FindingStatus => {
                let data: FindingStatusData = data_of(&draft.data, kind)?;
                let finding = self
                    .local_event(
                        inv,
                        batch,
                        &data.finding,
                        EventKind::FindingCreated,
                        "finding",
                    )
                    .await?;
                if kind == EventKind::FindingStatusProposed {
                    if !data.status.proposable() {
                        return Err(LedgerError::forbidden(
                            "Only the operator sets ready_for_review, duplicate or candidate",
                        ));
                    }
                    if draft.refs.is_empty() {
                        return Err(LedgerError::invalid("A proposal needs its evidence ref"));
                    }
                    if data.status == FindingStatus::Reproduced {
                        let origin = finding.data["run_id"].as_str().unwrap_or_default();
                        let supported = draft.refs.iter().any(|r| {
                            r.kind == RefKind::Run
                                && r.id != origin
                                && self
                                    .run_citable(caller, inv, &r.id)
                                    .is_ok_and(|fact| fact.state.finished_cleanly())
                        });
                        if !supported {
                            return Err(LedgerError::invalid(
                                "A reproduced proposal must cite another run that finished as completed or findings",
                            ));
                        }
                    }
                }
                ensure_ref(draft, Ref::new(RefKind::Finding, data.finding.clone()));
                json!({"finding": data.finding, "status": data.status})
            }
            EventKind::RunLinked => {
                let data: RunLinkedData = data_of(&draft.data, kind)?;
                self.run_citable(caller, inv, &data.run_id)?;
                ensure_ref(draft, Ref::run(data.run_id.clone()));
                json!({"run_id": data.run_id})
            }
            EventKind::SessionLinked => {
                let data: SessionLinkedData = data_of(&draft.data, kind)?;
                self.session_ok(inv, &data.session_id)?;
                ensure_ref(draft, Ref::new(RefKind::Session, data.session_id.clone()));
                json!({"session_id": data.session_id})
            }
            EventKind::ScanLinked => {
                let data: ScanLinkedData = data_of(&draft.data, kind)?;
                self.run_citable(caller, inv, &data.run_id)?;
                if !scan_id_ok(&data.scan_id) {
                    return Err(LedgerError::invalid("Unknown scan"));
                }
                let mut reference = Ref::new(RefKind::Scan, data.scan_id.clone());
                reference.run_id = Some(data.run_id.clone());
                ensure_ref(draft, reference);
                json!({"run_id": data.run_id, "scan_id": data.scan_id})
            }
            EventKind::TargetCreated => {
                let data: TargetCreatedData = data_of(&draft.data, kind)?;
                let value = match data.kind {
                    TargetType::Product => product_value(data.vendor.as_deref(), &data.value),
                    other => {
                        if data.vendor.is_some() {
                            return Err(LedgerError::invalid("Only a product has a vendor"));
                        }
                        normalise(other, &data.value)
                    }
                }
                .map_err(LedgerError::Invalid)?;
                let display = data.display.unwrap_or_else(|| data.value.trim().to_owned());
                text_ok(&display, 256, "A target's display value")?;
                let key = TargetKey::new(data.kind, value);
                let exists = batch.iter().any(|(_, event)| {
                    event.kind == EventKind::TargetCreated
                        && event.data["type"] == key.kind.as_str()
                        && event.data["value"] == key.value.as_str()
                }) || self.index.target_by_key(&inv.id, &key).await?.is_some();
                if exists {
                    return Err(LedgerError::Conflict(
                        "That target is already in this investigation".into(),
                    ));
                }
                json!({"type": key.kind, "value": key.value, "display": display})
            }
            EventKind::TargetAlias => {
                let data: AliasData = data_of(&draft.data, kind)?;
                let target = self.target_key(inv, batch, &data.target).await?;
                let alias = normalise(target.kind, &data.alias).map_err(LedgerError::Invalid)?;
                if alias == target.value {
                    return Err(LedgerError::invalid(
                        "An alias differs from the target's own value",
                    ));
                }
                json!({"target": data.target, "alias": alias, "state": data.state})
            }
            EventKind::TargetRelation => {
                let data: RelationData = data_of(&draft.data, kind)?;
                let from = self.target_key(inv, batch, &data.from).await?;
                let to = self.target_key(inv, batch, &data.to).await?;
                if data.from == data.to || from == to {
                    return Err(LedgerError::invalid(
                        "A relation joins two different targets",
                    ));
                }
                if !data.relation.allows(from.kind, to.kind) {
                    return Err(LedgerError::invalid(format!(
                        "{} does not join a {} to a {}",
                        data.relation.as_str(),
                        from.kind.as_str(),
                        to.kind.as_str()
                    )));
                }
                if data.version.is_some() && data.relation != Relation::UsesProduct {
                    return Err(LedgerError::invalid("Only uses_product carries a version"));
                }
                optional_text(data.version.as_ref(), 128, "A version")?;
                if let Some(run_id) = &data.run_id {
                    self.run_citable(caller, inv, run_id)?;
                }
                let mut value = json!({
                    "relation": data.relation, "from": data.from, "to": data.to, "state": data.state,
                });
                if let Some(version) = data.version {
                    value["version"] = json!(version);
                }
                if let Some(run_id) = data.run_id {
                    value["run_id"] = json!(run_id);
                }
                value
            }
            EventKind::ToolCall => {
                let data: ToolCallData = data_of(&draft.data, kind)?;
                if data.source != "glitch" && !valid_harness(&data.source) {
                    return Err(LedgerError::invalid("Unknown tool-call source"));
                }
                // A call belongs where its importer files it: a session's
                // calls in the session's investigation, a run's in the run's.
                if let Some(session_id) = &data.session_id {
                    self.session_ok(inv, session_id)?;
                    let filed = self
                        .facts()
                        .session(session_id)
                        .and_then(|fact| fact.investigation);
                    if filed.as_deref() != Some(inv.id.as_str()) {
                        return Err(LedgerError::invalid("Unknown session"));
                    }
                }
                if let Some(run_id) = &data.run_id {
                    let fact = self.run_ok(inv, run_id)?;
                    if data.session_id.is_none()
                        && fact.investigation.as_deref() != Some(inv.id.as_str())
                    {
                        return Err(LedgerError::invalid("Unknown run"));
                    }
                }
                if data.scan_id.as_deref().is_some_and(|id| !scan_id_ok(id)) {
                    return Err(LedgerError::invalid("Unknown scan"));
                }
                text_ok(&data.call_id, 256, "A call ID")?;
                optional_text(data.native_session.as_ref(), 256, "A native session")?;
                text_ok(&data.tool, 128, "A tool name")?;
                optional_text(data.call_at.as_ref(), 64, "call_at")?;
                optional_text(data.result_at.as_ref(), 64, "result_at")?;
                optional_text(data.withheld_reason.as_ref(), 256, "A withheld reason")?;
                if data.arguments.len() > 32 {
                    return Err(LedgerError::TooLarge("At most 32 arguments".into()));
                }
                let mut arguments = Map::new();
                for (name, value) in data.arguments {
                    text_ok(&name, 64, "An argument name")?;
                    let value = match value {
                        Value::String(text) => Value::String(cut(&text, 256)),
                        Value::Null => Value::Null,
                        other => Value::String(cut(&other.to_string(), 256)),
                    };
                    arguments.insert(name, value);
                }
                if data.result_sha256.as_deref().is_some_and(|sha| {
                    sha.len() != 64 || !sha.bytes().all(|b| b.is_ascii_hexdigit())
                }) {
                    return Err(LedgerError::invalid("result_sha256 is 64 hex characters"));
                }
                *taint = Taint::Tool;
                json!({
                    "source": data.source, "run_id": data.run_id, "session_id": data.session_id,
                    "scan_id": data.scan_id, "native_session": data.native_session,
                    "call_id": data.call_id, "tool": data.tool,
                    "status": data.status, "call_at": data.call_at, "result_at": data.result_at,
                    "arguments": arguments,
                    "result_excerpt": data.result_excerpt.map(|text| cut(&text, 512)),
                    "result_size": data.result_size, "result_sha256": data.result_sha256,
                    "content_state": data.content_state, "withheld_reason": data.withheld_reason,
                })
            }
            EventKind::AgentAttached => {
                let data: AttachedData = data_of(&draft.data, kind)?;
                text_ok(&data.attachment_id, 128, "An attachment ID")?;
                if AttachedRole::parse(&data.role).is_none() {
                    return Err(LedgerError::invalid("The role is reviewer or analyst"));
                }
                optional_text(data.label.as_ref(), 128, "A label")?;
                optional_text(data.expires_at.as_ref(), 64, "expires_at")?;
                json!({"attachment_id": data.attachment_id, "role": data.role, "evidence": data.evidence,
                       "label": data.label, "expires_at": data.expires_at})
            }
            EventKind::AgentDetached => {
                let data: DetachedData = data_of(&draft.data, kind)?;
                text_ok(&data.attachment_id, 128, "An attachment ID")?;
                json!({"attachment_id": data.attachment_id})
            }
            EventKind::ReadGranted => {
                let data: ReadGrantedData = data_of(&draft.data, kind)?;
                self.run_ok(inv, &data.run_id)?;
                if data.investigations.is_empty() || data.investigations.len() > MAX_REFS - 1 {
                    return Err(LedgerError::invalid(
                        "Grant between 1 and 15 investigations",
                    ));
                }
                let mut granted = BTreeSet::new();
                for other in &data.investigations {
                    // Another user's investigation is not found, exactly
                    // like one that does not exist.
                    self.visible(&caller.viewer, other)?;
                    granted.insert(other.clone());
                }
                ensure_ref(draft, Ref::run(data.run_id.clone()));
                for other in &granted {
                    ensure_ref(draft, Ref::new(RefKind::Investigation, other.clone()));
                }
                json!({"run_id": data.run_id, "investigations": granted})
            }
            EventKind::CaptureGap => {
                let data: CaptureGapData = data_of(&draft.data, kind)?;
                optional_text(data.source.as_ref(), 64, "A source")?;
                text_ok(&data.reason, 512, "A reason")?;
                json!({"source": data.source, "reason": data.reason})
            }
            EventKind::InvestigationUpdated => {
                let data: InvestigationData = data_of(&draft.data, kind)?;
                optional_text(data.title.as_ref(), 256, "The title")?;
                if let Some(description) = &data.target_description {
                    prose_ok(description, 2048, "The target description")?;
                }
                optional_text(data.program.as_ref(), 256, "The program")?;
                if data.title.is_none()
                    && data.target_description.is_none()
                    && data.program.is_none()
                {
                    return Err(LedgerError::invalid("Nothing to update"));
                }
                let mut value = json!({});
                for (key, field) in [
                    ("title", data.title),
                    ("target_description", data.target_description),
                    ("program", data.program),
                ] {
                    if let Some(field) = field {
                        value[key] = json!(field);
                    }
                }
                value
            }
            EventKind::RunRequest => {
                let data: RunRequestData = data_of(&draft.data, kind)?;
                if !valid_harness(&data.harness) {
                    return Err(LedgerError::invalid("Unknown harness"));
                }
                text_ok(&data.target, 4096, "A target")?;
                optional_text(data.mode.as_ref(), 32, "A mode")?;
                optional_text(data.target_host.as_ref(), 253, "A target host")?;
                if draft.body.chars().count() > RUN_REQUEST_INSTRUCTION_MAX {
                    return Err(LedgerError::invalid(format!(
                        "The instruction is over {RUN_REQUEST_INSTRUCTION_MAX} characters"
                    )));
                }
                if !draft.refs.is_empty() || draft.thread.is_some() {
                    return Err(LedgerError::invalid(
                        "A run request carries no refs and starts its own thread",
                    ));
                }
                self.run_request_budget(caller, inv, writer, batch).await?;
                let mut value = json!({
                    "harness": data.harness, "target": data.target,
                    "needs_engagement": data.needs_engagement,
                });
                if let Some(mode) = data.mode {
                    value["mode"] = json!(mode);
                }
                if let Some(host) = data.target_host {
                    value["target_host"] = json!(host);
                }
                value
            }
            EventKind::RunRequestDecided => {
                let data: RunRequestDecidedData = data_of(&draft.data, kind)?;
                self.local_event(
                    inv,
                    batch,
                    &data.request,
                    EventKind::RunRequest,
                    "run request",
                )
                .await?;
                if self.decision_of(inv, batch, &data.request).await?.is_some() {
                    return Err(LedgerError::Conflict(
                        "That run request is already decided".into(),
                    ));
                }
                match (data.decision, &data.run_id) {
                    (Decision::Approved, Some(run_id)) => {
                        self.run_citable(caller, inv, run_id)?;
                        ensure_ref(draft, Ref::run(run_id.clone()));
                    }
                    (Decision::Rejected, None) => {}
                    _ => {
                        return Err(LedgerError::invalid(
                            "An approval names its run, and only it does",
                        ));
                    }
                }
                ensure_ref(draft, Ref::new(RefKind::Event, data.request.clone()));
                let mut value = json!({"request": data.request, "decision": data.decision});
                if let Some(run_id) = data.run_id {
                    value["run_id"] = json!(run_id);
                }
                value
            }
            EventKind::TaskCreated
            | EventKind::TaskClaimed
            | EventKind::TaskReleased
            | EventKind::TaskCompleted => {
                return Err(LedgerError::invalid("Task events are checked as tasks"));
            }
            EventKind::Recovery => unreachable!("refused above"),
        })
    }

    /// Append a `recovery` event under the writer lock, from the ledger
    /// itself. Used at the start gate and for refused uploads.
    pub(crate) async fn record_recovery(
        &self,
        inv: &Inv,
        restore: Option<&RestoreSignal>,
        issues: Vec<String>,
    ) -> Result<Event> {
        let mut writer = inv.writer.lock().await;
        let integrity = inv.integrity();
        let mut body = Vec::new();
        let mut data = json!({
            "last_good_seq": writer.last_seq,
            "epoch": writer.epoch,
            "issues": issues,
        });
        if let Some(signal) = restore {
            data["reason"] = json!("restore");
            data["restore"] = json!(signal.label());
            data["events_after_last_receipt_may_be_lost"] = json!(true);
            body.push(format!(
                "Opened on a new volume (restore: {}) in epoch {}. The history ends at seq {}; events accepted after the last mirror receipt may be lost.",
                signal.label().unwrap_or("unknown"),
                writer.epoch,
                writer.last_seq
            ));
            if let RestoreSignal::OperatorOverride { user_id } = signal {
                // Who overrode is told only to that user's investigations.
                if *user_id == inv.user_id {
                    data["override_by"] = json!(user_id);
                    body.push(format!(
                        "You ({user_id}) opened it without a restore signal."
                    ));
                } else {
                    body.push("An operator opened it without a restore signal.".into());
                }
            }
        } else {
            data["reason"] = json!("verify");
        }
        let issue_set: BTreeSet<&String> = issues.iter().collect();
        let torn: Vec<&String> = integrity
            .torn
            .iter()
            .filter(|name| issue_set.contains(&format!("torn:{name}")))
            .collect();
        let orphans: Vec<&segment::Orphan> = integrity
            .orphans
            .iter()
            .filter(|orphan| issue_set.contains(&orphan.issue()))
            .collect();
        if !torn.is_empty() {
            body.push(format!(
                "Ignored a torn final line in {}; the file was not truncated and writing continues in a new segment.",
                torn.iter().map(|name| name.as_str()).collect::<Vec<_>>().join(", ")
            ));
        }
        if !orphans.is_empty() {
            body.push(format!(
                "The chain breaks after seq {}; {} later line(s) are orphaned outside the history and left in place. New events continue in epoch {}.",
                writer.last_seq,
                orphans.iter().map(|orphan| orphan.lines).sum::<u64>(),
                writer.epoch
            ));
        }
        data["torn"] = json!(torn);
        data["orphaned"] = json!(orphans);
        self.append_recovery(inv, &mut writer, body.join(" "), data, &issues)
            .await
    }

    async fn append_recovery(
        &self,
        inv: &Inv,
        writer: &mut Writer,
        body: String,
        data: Value,
        issues: &[String],
    ) -> Result<Event> {
        let seq = writer.last_seq + 1;
        let id = EventId {
            instance: self.instance_id().to_owned(),
            investigation: inv.id.clone(),
            epoch: writer.epoch,
            seq,
        }
        .to_string();
        let event = Event {
            schema: SCHEMA,
            seq,
            epoch: writer.epoch,
            prev: writer.last_hash.clone(),
            at: now(),
            actor: Actor::new(ActorKind::Server),
            kind: EventKind::Recovery,
            thread_id: id.clone(),
            id,
            body: cut(&body, MAX_BODY / 2),
            refs: Vec::new(),
            taint: Taint::System,
            idempotency_key: None,
            native_at: None,
            source_key: None,
            data,
        };
        let line = serde_json::to_string(&event)?;
        if line.len() > MAX_LINE {
            return Err(LedgerError::TooLarge(
                "The recovery event is over the line limit".into(),
            ));
        }
        self.commit(inv, writer, vec![(line, event.clone())], true)
            .await?;
        writer.reported.extend(issues.iter().cloned());
        Ok(event)
    }

    /// The sidecar reported that Swarm refused a segment upload
    /// (`diverged`). `path` is relative to the ledger root:
    /// `users/<key>/investigations/<id>/<segment>`. The segment is closed
    /// for good, a `recovery` event names it, and writing continues in a
    /// new segment. Returns `None` if it was already recorded.
    pub async fn upload_refused(&self, path: &str) -> Result<Option<Event>> {
        let _open = self.writes.read().await;
        let _replay = self.writable()?;
        let parts: Vec<&str> = path.trim_start_matches('/').split('/').collect();
        let ["users", key, "investigations", id, name] = parts.as_slice() else {
            return Err(LedgerError::NotFound);
        };
        if segment::parse_segment_name(name).is_none() {
            return Err(LedgerError::NotFound);
        }
        let inv = self
            .all()
            .into_iter()
            .find(|inv| {
                inv.id == *id && inv.user_key == *key && !inv.deleted.load(Ordering::SeqCst)
            })
            .ok_or(LedgerError::NotFound)?;
        if !inv.dir.join(name).is_file() {
            return Err(LedgerError::NotFound);
        }
        let mut writer = inv.writer.lock().await;
        if !writer.ready {
            return Err(LedgerError::ReadOnly(
                "the investigation is not open yet".into(),
            ));
        }
        if writer.refused.contains(*name) {
            return Ok(None);
        }
        if writer
            .active
            .as_ref()
            .is_some_and(|active| active.name == *name)
            && let Some(mut active) = writer.active.take()
        {
            active.sync()?;
        }
        writer.refused.insert((*name).to_owned());
        {
            let mut integrity = inv.integrity.lock().unwrap_or_else(|e| e.into_inner());
            integrity.refused = writer.refused.iter().cloned().collect();
        }
        let issue = format!("refused:{name}");
        let data = json!({
            "reason": "upload_refused",
            "segment": name,
            "refused": [name],
            "issues": [issue],
            "last_good_seq": writer.last_seq,
            "epoch": writer.epoch,
        });
        let body = format!(
            "Swarm refused the upload of {name}: it is not in the durable copy. The segment is closed and kept as evidence; writing continues in a new segment."
        );
        self.append_recovery(&inv, &mut writer, body, data, &[issue])
            .await
            .map(Some)
    }

    /// Mark an investigation deleted (operator only): the manifest is
    /// rewritten with `deleted_at` and the investigation disappears from
    /// every view at once. Its segments stay until [`Ledger::purge`],
    /// which the caller runs once the manifest's mirror receipt arrives.
    pub async fn delete_investigation(&self, caller: &Caller, id: &str) -> Result<()> {
        let _open = self.writes.read().await;
        let _replay = self.writable()?;
        if caller.actor.kind != ActorKind::Operator {
            return Err(LedgerError::forbidden(
                "Only the operator deletes investigations",
            ));
        }
        let inv = self.visible(&caller.viewer, id)?;
        let _writer = inv.writer.lock().await;
        let mut manifest = inv.manifest.clone();
        manifest.deleted_at = Some(now());
        write_atomically(
            &inv.dir,
            "manifest.json",
            &serde_json::to_vec_pretty(&manifest)?,
        )?;
        inv.deleted.store(true, Ordering::SeqCst);
        self.index.remove(&inv.id).await?;
        Ok(())
    }

    /// Remove the segments of an investigation marked deleted. The
    /// manifest stays, so a replay that restores segments is still read as
    /// deleted.
    pub async fn purge(&self, id: &str) -> Result<()> {
        let _open = self.writes.read().await;
        let inv = self
            .all()
            .into_iter()
            .find(|inv| inv.id == id && inv.deleted.load(Ordering::SeqCst))
            .ok_or(LedgerError::NotFound)?;
        let mut writer = inv.writer.lock().await;
        writer.active = None;
        for segment in segment::list_segments(&inv.dir)? {
            let size = fs::metadata(&segment.path).map_or(0, |m| m.len());
            fs::remove_file(&segment.path)?;
            self.root_bytes.fetch_sub(
                size.min(self.root_bytes.load(Ordering::SeqCst)),
                Ordering::SeqCst,
            );
        }
        writer.bytes = 0;
        Ok(())
    }

    /// Record which investigations a run may read: `read_granted` in its
    /// home investigation (operator only, own investigations only).
    /// Returns the run's read set, home included.
    pub async fn grant_read(
        &self,
        operator: &Caller,
        home: &str,
        run_id: &str,
        others: &[String],
    ) -> Result<BTreeSet<String>> {
        let draft = Draft::new(EventKind::ReadGranted, "")
            .with_data(json!({"run_id": run_id, "investigations": others}));
        self.append(operator, home, draft).await?;
        self.read_set(&operator.viewer, home, run_id).await
    }

    /// Ensure a target exists in the investigation; returns its ID.
    pub async fn ensure_target(
        &self,
        caller: &Caller,
        id: &str,
        key: &TargetKey,
        display: &str,
    ) -> Result<String> {
        let inv = self.writable_inv(caller, id)?;
        if let Some(existing) = self.index.target_by_key(&inv.id, key).await? {
            return Ok(existing);
        }
        let draft = Draft::new(EventKind::TargetCreated, "")
            .with_data(json!({"type": key.kind, "value": key.value, "display": display}));
        match self.append(caller, id, draft).await {
            Ok(event) => Ok(event.id),
            Err(LedgerError::Conflict(_)) => self
                .index
                .target_by_key(&inv.id, key)
                .await?
                .ok_or(LedgerError::NotFound),
            Err(error) => Err(error),
        }
    }

    /// Link a parent-agent session to the investigation it was filed in at
    /// creation (`session_linked`, by the server). Idempotent.
    pub async fn link_session(
        &self,
        user_id: &str,
        investigation: &str,
        session_id: &str,
    ) -> Result<Event> {
        let server = Caller::server(user_id, investigation)?;
        let draft = Draft::new(EventKind::SessionLinked, "")
            .with_data(json!({"session_id": session_id}))
            .with_idempotency_key(format!("session_linked:{session_id}"));
        self.append(&server, investigation, draft).await
    }

    /// A parent-agent session's write budget ([`crate::RUN_WRITE_BUDGET`]),
    /// kept for the life of this ledger and, the first time, seeded with
    /// the session's writes already in its investigation.
    pub async fn session_budget(
        &self,
        user_id: &str,
        investigation: &str,
        session_id: &str,
    ) -> Result<Arc<crate::viewer::WriteBudget>> {
        if let Some(budget) = self
            .session_budgets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(session_id)
        {
            return Ok(budget.clone());
        }
        let inv = self.visible(&crate::viewer::Viewer::operator(user_id)?, investigation)?;
        let used: i64 = sqlx::query_scalar(&format!(
            "SELECT COUNT(*) FROM events WHERE user_key = ? AND inv = ? AND actor_kind = 'glitch'
               AND json_extract(line, '$.actor.session_id') = ? AND {UNCHARGED_SQL}"
        ))
        .bind(&inv.user_key)
        .bind(&inv.id)
        .bind(session_id)
        .fetch_one(&self.index.pool)
        .await?;
        let budget = crate::viewer::WriteBudget::with_used(
            crate::viewer::RUN_WRITE_BUDGET,
            u32::try_from(used).unwrap_or(u32::MAX),
        );
        Ok(self
            .session_budgets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(session_id.to_owned())
            .or_insert(budget)
            .clone())
    }

    /// The genesis hash an investigation's first event chains to.
    pub fn genesis(investigation: &str) -> String {
        genesis(investigation)
    }
}

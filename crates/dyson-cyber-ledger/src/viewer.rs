//! Who is asking. Every function that returns ledger data takes a
//! [`Viewer`]; every write takes a [`Caller`] (a viewer plus the actor the
//! server records). There is no unscoped query.
//!
//! A viewer always has a user. A `local` TCP caller has none, so the router
//! cannot build a viewer for it and it gets no ledger data.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use crate::error::{LedgerError, Result};
use crate::ids::{plain, user_key, valid_id, valid_user_id};
use crate::model::{Actor, ActorKind, valid_harness};
use dyson_common::cyber_ledger::AttachedRole;

/// Writes per run capability.
pub const RUN_WRITE_BUDGET: u32 = 200;
/// Writes per attachment (every role).
pub const ATTACHMENT_WRITE_BUDGET: u32 = 500;
/// `run_request` events per attachment, ever.
pub const RUN_REQUEST_BUDGET: u32 = 20;
/// `run_request` events of one attachment waiting for a decision at once.
pub const RUN_REQUEST_PENDING: u32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewerRole {
    /// A person: sees everything of their own, including tool-call result
    /// excerpts in search.
    Operator,
    /// An agent or the importer: sees only its read set, and tool-call
    /// result excerpts only through `read_event`.
    Agent,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Viewer {
    user_id: String,
    user_key: String,
    role: ViewerRole,
    /// `None`: every investigation of the user (the operator).
    read_set: Option<BTreeSet<String>>,
}

impl Viewer {
    /// A person Swarm authenticated: all of their own investigations.
    pub fn operator(user_id: &str) -> Result<Self> {
        Self::build(user_id, ViewerRole::Operator, None)
    }

    /// A capability's view: the investigations in `read_set` that belong
    /// to `user_id`. Anything else in the set is simply invisible.
    pub fn scoped(user_id: &str, read_set: impl IntoIterator<Item = String>) -> Result<Self> {
        let read_set: BTreeSet<String> = read_set.into_iter().filter(|id| valid_id(id)).collect();
        Self::build(user_id, ViewerRole::Agent, Some(read_set))
    }

    fn build(user_id: &str, role: ViewerRole, read_set: Option<BTreeSet<String>>) -> Result<Self> {
        if !valid_user_id(user_id) {
            return Err(LedgerError::invalid("A viewer needs a user"));
        }
        Ok(Self {
            user_id: user_id.to_owned(),
            user_key: user_key(user_id),
            role,
            read_set,
        })
    }

    pub fn user_id(&self) -> &str {
        &self.user_id
    }

    pub fn user_key(&self) -> &str {
        &self.user_key
    }

    pub fn role(&self) -> ViewerRole {
        self.role
    }

    pub fn is_operator(&self) -> bool {
        self.role == ViewerRole::Operator
    }

    /// The read set, `None` meaning all of the user's.
    pub fn read_set(&self) -> Option<&BTreeSet<String>> {
        self.read_set.as_ref()
    }

    /// Whether an investigation owned by `owner_key` is visible.
    pub(crate) fn can_read(&self, investigation: &str, owner_key: &str) -> bool {
        owner_key == self.user_key
            && self
                .read_set
                .as_ref()
                .is_none_or(|set| set.contains(investigation))
    }
}

/// A capability's write budget: a countable hook, shared by every request
/// made with the capability.
#[derive(Debug)]
pub struct WriteBudget {
    limit: u32,
    used: AtomicU32,
}

impl WriteBudget {
    pub fn new(limit: u32) -> Arc<Self> {
        Arc::new(Self {
            limit,
            used: AtomicU32::new(0),
        })
    }

    /// A budget of which `used` writes are already spent (an attachment's
    /// earlier writes, counted from the ledger).
    pub fn with_used(limit: u32, used: u32) -> Arc<Self> {
        Arc::new(Self {
            limit,
            used: AtomicU32::new(used.min(limit)),
        })
    }

    pub fn limit(&self) -> u32 {
        self.limit
    }

    pub fn used(&self) -> u32 {
        self.used.load(Ordering::SeqCst)
    }

    pub fn remaining(&self) -> u32 {
        self.limit.saturating_sub(self.used())
    }

    pub(crate) fn try_take(&self, count: u32) -> bool {
        let mut used = self.used.load(Ordering::SeqCst);
        loop {
            let Some(total) = used.checked_add(count).filter(|&total| total <= self.limit) else {
                return false;
            };
            match self
                .used
                .compare_exchange(used, total, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => return true,
                Err(actual) => used = actual,
            }
        }
    }

    pub(crate) fn refund(&self, count: u32) {
        let mut used = self.used.load(Ordering::SeqCst);
        loop {
            match self.used.compare_exchange(
                used,
                used.saturating_sub(count),
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return,
                Err(actual) => used = actual,
            }
        }
    }
}

/// A writer: the viewer it reads as, the actor recorded on its events, the
/// one investigation it may write (`None` for the operator: any of their
/// own) and its write budget.
#[derive(Debug, Clone)]
pub struct Caller {
    pub(crate) viewer: Viewer,
    pub(crate) actor: Actor,
    pub(crate) home: Option<String>,
    pub(crate) budget: Option<Arc<WriteBudget>>,
    /// An attached actor's role; `None` for every other actor.
    pub(crate) role: Option<AttachedRole>,
}

fn home_id(home: &str) -> Result<String> {
    if valid_id(home) {
        Ok(home.to_owned())
    } else {
        Err(LedgerError::NotFound)
    }
}

fn with_home(home: &str, read_set: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut set: Vec<String> = read_set.into_iter().collect();
    set.push(home.to_owned());
    set
}

impl Caller {
    /// The operator: the stamped user ID, any of their own investigations.
    pub fn operator(user_id: &str) -> Result<Self> {
        let viewer = Viewer::operator(user_id)?;
        let mut actor = Actor::new(ActorKind::Operator);
        actor.user_id = Some(user_id.to_owned());
        Ok(Self {
            viewer,
            actor,
            home: None,
            budget: None,
            role: None,
        })
    }

    /// A harness run's capability: writes to `home`, reads `read_set` plus
    /// `home`, as the user of its home investigation.
    pub fn run(
        user_id: &str,
        harness: &str,
        run_id: &str,
        home: &str,
        read_set: impl IntoIterator<Item = String>,
        budget: Arc<WriteBudget>,
    ) -> Result<Self> {
        if !valid_harness(harness) {
            return Err(LedgerError::invalid("Unknown harness"));
        }
        if !valid_id(run_id) {
            return Err(LedgerError::invalid("Unknown run"));
        }
        let home = home_id(home)?;
        let mut actor = Actor::new(ActorKind::Harness(harness.to_owned()));
        actor.run_id = Some(run_id.to_owned());
        Ok(Self {
            viewer: Viewer::scoped(user_id, with_home(&home, read_set))?,
            actor,
            home: Some(home),
            budget: Some(budget),
            role: None,
        })
    }

    /// Glitch's parent agent in one session.
    pub fn parent_agent(
        user_id: &str,
        session_id: &str,
        home: &str,
        read_set: impl IntoIterator<Item = String>,
        budget: Option<Arc<WriteBudget>>,
    ) -> Result<Self> {
        if !valid_id(session_id) {
            return Err(LedgerError::invalid("Unknown session"));
        }
        let home = home_id(home)?;
        let mut actor = Actor::new(ActorKind::Glitch);
        actor.session_id = Some(session_id.to_owned());
        Ok(Self {
            viewer: Viewer::scoped(user_id, with_home(&home, read_set))?,
            actor,
            home: Some(home),
            budget,
            role: None,
        })
    }

    /// An attached reviewer: reads and writes its one investigation only.
    pub fn attached(
        user_id: &str,
        attachment_id: &str,
        home: &str,
        budget: Arc<WriteBudget>,
    ) -> Result<Self> {
        Self::attached_as(user_id, attachment_id, home, AttachedRole::Reviewer, budget)
    }

    /// An attached agent with `role`: reads and writes its one
    /// investigation only; the role decides which kinds it may write.
    pub fn attached_as(
        user_id: &str,
        attachment_id: &str,
        home: &str,
        role: AttachedRole,
        budget: Arc<WriteBudget>,
    ) -> Result<Self> {
        if !plain(attachment_id, 128) {
            return Err(LedgerError::invalid("Unknown attachment"));
        }
        let home = home_id(home)?;
        let mut actor = Actor::new(ActorKind::Attached);
        actor.attachment_id = Some(attachment_id.to_owned());
        actor.user_id = Some(user_id.to_owned());
        Ok(Self {
            viewer: Viewer::scoped(user_id, [home.clone()])?,
            actor,
            home: Some(home),
            budget: Some(budget),
            role: Some(role),
        })
    }

    /// Deterministic import code reading `source` for one investigation.
    pub fn importer(user_id: &str, source: &str, home: &str) -> Result<Self> {
        if !valid_harness(source) && source != "glitch" {
            return Err(LedgerError::invalid("Unknown source"));
        }
        let home = home_id(home)?;
        let mut actor = Actor::new(ActorKind::Importer);
        actor.source = Some(source.to_owned());
        Ok(Self {
            viewer: Viewer::scoped(user_id, [home.clone()])?,
            actor,
            home: Some(home),
            budget: None,
            role: None,
        })
    }

    /// The ledger server itself, for links made when a run or session is
    /// created in an investigation (`run_linked`, `session_linked`,
    /// `scan_linked`). It cannot write anything else.
    pub fn server(user_id: &str, home: &str) -> Result<Self> {
        let home = home_id(home)?;
        Ok(Self {
            viewer: Viewer::scoped(user_id, [home.clone()])?,
            actor: Actor::new(ActorKind::Server),
            home: Some(home),
            budget: None,
            role: None,
        })
    }

    pub fn viewer(&self) -> &Viewer {
        &self.viewer
    }

    pub fn actor(&self) -> &Actor {
        &self.actor
    }

    pub fn home(&self) -> Option<&str> {
        self.home.as_deref()
    }

    pub fn budget(&self) -> Option<&Arc<WriteBudget>> {
        self.budget.as_ref()
    }

    /// An attached actor's role; `None` for every other actor.
    pub fn attached_role(&self) -> Option<AttachedRole> {
        self.role
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budgets_count_and_refund() {
        let budget = WriteBudget::new(2);
        assert!(budget.try_take(1));
        assert!(budget.try_take(1));
        assert!(!budget.try_take(1));
        budget.refund(1);
        assert_eq!(budget.remaining(), 1);
        assert!(!budget.try_take(2));
    }

    #[test]
    fn a_viewer_needs_a_user_and_scopes_by_user_key() {
        assert!(Viewer::operator("").is_err());
        let a = "0123456789abcdef0123456789abcdef".to_owned();
        let viewer = Viewer::scoped("alice", [a.clone()]).unwrap();
        assert!(viewer.can_read(&a, &user_key("alice")));
        assert!(!viewer.can_read(&a, &user_key("bob")));
        assert!(!viewer.can_read(&"f".repeat(32), &user_key("alice")));
    }
}

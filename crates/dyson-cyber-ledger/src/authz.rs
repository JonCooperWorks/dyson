//! Who may write which event kind: the "Who may write" column of the
//! design's event-kind table, as one function over (actor kind, event kind,
//! link state). Everything the server writes for itself (`recovery`) is
//! refused to callers elsewhere; this table only answers whether an actor
//! kind may ever write the kind.

use serde::{Deserialize, Serialize};

use crate::model::{ActorKind, EventKind};
use dyson_common::cyber_ledger::AttachedRole;

/// The state an alias or relation event sets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkState {
    Proposed,
    Confirmed,
    Rejected,
}

impl LinkState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Proposed => "proposed",
            Self::Confirmed => "confirmed",
            Self::Rejected => "rejected",
        }
    }
}

/// May an actor of this kind write this event kind? `state` is the alias or
/// relation state for `target_alias` / `target_relation` and ignored
/// otherwise. An attached actor is taken as a `reviewer`; see
/// [`may_write_as`] for its role.
pub fn may_write(actor: &ActorKind, kind: EventKind, state: Option<LinkState>) -> bool {
    may_write_as(actor, None, kind, state)
}

/// [`may_write`] with an attached actor's role (`None`: `reviewer`, the
/// weakest; ignored for every other actor).
///
/// - `reviewer`: reviews, notes, questions, replies, status proposals, and
///   claims, releases and completes tasks.
/// - `analyst`: a reviewer that also writes hypotheses, observations,
///   `run_request` and creates tasks.
///
/// Tasks: the operator, the parent agent, harness runs and an analyst
/// create them; those and a reviewer claim, release and complete them.
/// The importer, `local` and the server do neither.
///
/// No attached agent creates findings, sets a status, decides a run
/// request or attaches anything. `run_request_decided` is the operator's,
/// and even the operator writes it only through the approve and reject
/// routes (`Ledger::decide_run_request`).
pub fn may_write_as(
    actor: &ActorKind,
    role: Option<AttachedRole>,
    kind: EventKind,
    state: Option<LinkState>,
) -> bool {
    use EventKind::*;
    let proposal = state == Some(LinkState::Proposed);
    match actor {
        // No user, so no ledger access at all (User separation).
        ActorKind::Local => false,
        ActorKind::Operator => !matches!(kind, ToolCall | CaptureGap | Recovery | RunRequest),
        ActorKind::Attached => match kind {
            Review
            | Note
            | Question
            | Reply
            | FindingStatusProposed
            | TaskClaimed
            | TaskReleased
            | TaskCompleted => true,
            Hypothesis | Observation | RunRequest | TaskCreated => {
                role == Some(AttachedRole::Analyst)
            }
            _ => false,
        },
        ActorKind::Glitch => match kind {
            Note
            | Question
            | Reply
            | Hypothesis
            | Observation
            | Review
            | FindingCreated
            | FindingEvidence
            | FindingStatusProposed
            | TaskCreated
            | TaskClaimed
            | TaskReleased
            | TaskCompleted => true,
            TargetAlias | TargetRelation => proposal,
            _ => false,
        },
        ActorKind::Harness(_) => match kind {
            Note
            | Question
            | Reply
            | Hypothesis
            | Observation
            | FindingCreated
            | FindingEvidence
            | FindingStatusProposed
            | TaskCreated
            | TaskClaimed
            | TaskReleased
            | TaskCompleted => true,
            TargetAlias | TargetRelation => proposal,
            _ => false,
        },
        ActorKind::Importer => match kind {
            Note
            | Question
            | Reply
            | Hypothesis
            | Observation
            | FindingCreated
            | FindingEvidence
            | FindingStatusProposed
            | ToolCall
            | CaptureGap
            | TargetCreated => true,
            TargetAlias | TargetRelation => proposal,
            _ => false,
        },
        ActorKind::Server => matches!(kind, Recovery | RunLinked | SessionLinked | ScanLinked),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn every_actor() -> Vec<ActorKind> {
        vec![
            ActorKind::Operator,
            ActorKind::Local,
            ActorKind::Glitch,
            ActorKind::Harness("strix".into()),
            ActorKind::Attached,
            ActorKind::Importer,
            ActorKind::Server,
        ]
    }

    #[test]
    fn operator_only_kinds_are_refused_to_everyone_else() {
        for kind in [
            EventKind::FindingStatus,
            EventKind::AgentAttached,
            EventKind::AgentDetached,
            EventKind::ReadGranted,
            EventKind::InvestigationUpdated,
            EventKind::RunRequestDecided,
        ] {
            for actor in every_actor() {
                for role in [
                    None,
                    Some(AttachedRole::Reviewer),
                    Some(AttachedRole::Analyst),
                ] {
                    assert_eq!(
                        may_write_as(&actor, role, kind, None),
                        actor == ActorKind::Operator,
                        "{actor:?} {role:?} {kind}"
                    );
                }
            }
        }
        for state in [LinkState::Confirmed, LinkState::Rejected] {
            for kind in [EventKind::TargetAlias, EventKind::TargetRelation] {
                for actor in every_actor() {
                    assert_eq!(
                        may_write(&actor, kind, Some(state)),
                        actor == ActorKind::Operator
                    );
                }
            }
        }
    }

    #[test]
    fn an_analyst_adds_hypotheses_observations_and_run_requests_only() {
        let analyst = Some(AttachedRole::Analyst);
        for kind in EventKind::ALL {
            let reviewer = may_write_as(
                &ActorKind::Attached,
                Some(AttachedRole::Reviewer),
                kind,
                None,
            );
            // No role is the reviewer.
            assert_eq!(
                may_write(&ActorKind::Attached, kind, None),
                reviewer,
                "{kind}"
            );
            let added = matches!(
                kind,
                EventKind::Hypothesis
                    | EventKind::Observation
                    | EventKind::RunRequest
                    | EventKind::TaskCreated
            );
            assert_eq!(
                may_write_as(&ActorKind::Attached, analyst, kind, None),
                reviewer || added,
                "{kind}"
            );
            if added {
                assert!(!reviewer, "a reviewer may not write {kind}");
            }
        }
        // Neither attached role creates findings, sets a status or decides.
        for role in [Some(AttachedRole::Reviewer), analyst] {
            for kind in [
                EventKind::FindingCreated,
                EventKind::FindingEvidence,
                EventKind::FindingStatus,
                EventKind::RunRequestDecided,
                EventKind::AgentAttached,
                EventKind::ReadGranted,
            ] {
                assert!(
                    !may_write_as(&ActorKind::Attached, role, kind, None),
                    "{role:?} {kind}"
                );
            }
        }
        // A run request is the analyst's alone: not the operator's, an
        // agent's, a harness's, the importer's or the server's.
        for actor in every_actor() {
            for role in [None, Some(AttachedRole::Reviewer), analyst] {
                assert_eq!(
                    may_write_as(&actor, role, EventKind::RunRequest, None),
                    actor == ActorKind::Attached && role == analyst,
                    "{actor:?} {role:?}"
                );
            }
        }
    }

    #[test]
    fn task_kinds_follow_the_board_rules() {
        let strix = ActorKind::Harness("strix".into());
        let reviewer = Some(AttachedRole::Reviewer);
        let analyst = Some(AttachedRole::Analyst);
        for kind in [
            EventKind::TaskClaimed,
            EventKind::TaskReleased,
            EventKind::TaskCompleted,
        ] {
            for actor in [ActorKind::Operator, ActorKind::Glitch, strix.clone()] {
                assert!(may_write(&actor, kind, None), "{actor:?} {kind}");
            }
            assert!(may_write_as(&ActorKind::Attached, reviewer, kind, None));
            assert!(may_write_as(&ActorKind::Attached, analyst, kind, None));
            for actor in [ActorKind::Importer, ActorKind::Local, ActorKind::Server] {
                assert!(!may_write(&actor, kind, None), "{actor:?} {kind}");
            }
        }
        let created = EventKind::TaskCreated;
        for actor in [ActorKind::Operator, ActorKind::Glitch, strix] {
            assert!(may_write(&actor, created, None), "{actor:?}");
        }
        assert!(may_write_as(&ActorKind::Attached, analyst, created, None));
        assert!(!may_write_as(&ActorKind::Attached, reviewer, created, None));
        for actor in [ActorKind::Importer, ActorKind::Local, ActorKind::Server] {
            assert!(!may_write(&actor, created, None), "{actor:?}");
        }
    }

    #[test]
    fn the_table_rows() {
        let strix = ActorKind::Harness("strix".into());
        assert!(may_write(&strix, EventKind::Note, None));
        assert!(!may_write(&strix, EventKind::Review, None));
        assert!(may_write(&ActorKind::Glitch, EventKind::Review, None));
        assert!(may_write(&ActorKind::Attached, EventKind::Review, None));
        assert!(!may_write(
            &ActorKind::Attached,
            EventKind::FindingCreated,
            None
        ));
        assert!(!may_write(
            &ActorKind::Attached,
            EventKind::Hypothesis,
            None
        ));
        assert!(may_write(&ActorKind::Importer, EventKind::ToolCall, None));
        assert!(!may_write(&ActorKind::Operator, EventKind::ToolCall, None));
        assert!(may_write(
            &ActorKind::Importer,
            EventKind::TargetCreated,
            None
        ));
        assert!(!may_write(&strix, EventKind::TargetCreated, None));
        assert!(may_write(
            &strix,
            EventKind::TargetRelation,
            Some(LinkState::Proposed)
        ));
        assert!(!may_write(
            &ActorKind::Attached,
            EventKind::TargetRelation,
            Some(LinkState::Proposed)
        ));
        assert!(may_write(&ActorKind::Server, EventKind::RunLinked, None));
        assert!(!may_write(&strix, EventKind::RunLinked, None));
        assert!(may_write(&ActorKind::Server, EventKind::Recovery, None));
        for kind in EventKind::ALL {
            assert!(!may_write(
                &ActorKind::Local,
                kind,
                Some(LinkState::Proposed)
            ));
            if kind != EventKind::Recovery {
                continue;
            }
            for actor in every_actor() {
                assert_eq!(may_write(&actor, kind, None), actor == ActorKind::Server);
            }
        }
    }
}

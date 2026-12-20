//! Pure transitions for the Campaign and Dispatch models. The host authenticates
//! actors, verifies provider observations and receipts, and commits the new state
//! against the revision it read. A command alone never performs external I/O.
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// A reviewer seat. The charter supplies eligible, canonical principal IDs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeatRule {
    pub eligible: BTreeSet<String>,
    pub requires_cuda: bool,
}

/// One design ruling, independent of the code head. Advance the generation
/// on reopen, edit, reassignment or withdrawal, even if the text is unchanged.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ruling {
    pub issue: String,
    pub generation: u64,
    /// Stable proposal ID including its body revision.
    pub proposal: String,
    /// Current Jira assignee, or None while the ruling is unassigned.
    pub assignee: Option<String>,
}

impl Ruling {
    fn validate(&self) -> Result<()> {
        ensure!(
            valid(&self.issue) && valid(&self.proposal),
            "invalid ruling basis"
        );
        ensure!(
            self.assignee.as_deref().is_none_or(valid),
            "invalid assignee"
        );
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Charter {
    pub manager: String,
    /// Authorized installation for verified provider observations and writes.
    pub writer: String,
    pub nominators: BTreeSet<String>,
    pub seats: BTreeMap<String, SeatRule>,
    pub head: String,
    pub ruling: Ruling,
}

/// The actor comes from the authenticated envelope, never from this payload.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Command {
    Nominate {
        seat: String,
        candidate: String,
    },
    Assign {
        seat: String,
        candidate: String,
        epoch: u64,
    },
    Accept {
        seat: String,
    },
    Decline {
        seat: String,
    },
    Handover {
        manager: String,
        epoch: u64,
    },
    Push {
        head: String,
    },
    Revise {
        ruling: Ruling,
    },
    Agree {
        ruling: Ruling,
    },
    Review {
        seat: String,
        head: String,
    },
    Verify {
        seat: String,
        head: String,
    },
    Decide {
        epoch: u64,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Assignment {
    member: String,
    accepted: bool,
    review: Option<String>,
    cuda: Option<String>,
}

/// Persist only snapshots produced by the reducer. New campaigns start from
/// an authorized charter via [Campaign::new], never an incoming snapshot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Campaign {
    charter: Charter,
    epoch: u64,
    nominations: BTreeMap<String, BTreeSet<String>>,
    assignments: BTreeMap<String, Assignment>,
    vote: Option<Ruling>,
    decided: bool,
}

fn valid(value: &str) -> bool {
    !value.is_empty() && value.trim() == value && !value.chars().any(char::is_control)
}

impl Campaign {
    pub fn new(charter: Charter) -> Result<Self> {
        ensure!(
            valid(&charter.manager) && valid(&charter.writer),
            "invalid authority"
        );
        ensure!(valid(&charter.head), "invalid head");
        ensure!(
            charter.nominators.iter().all(|n| valid(n)),
            "invalid nominator"
        );
        ensure!(!charter.seats.is_empty(), "no required seats");
        for (name, rule) in &charter.seats {
            ensure!(
                valid(name) && !rule.eligible.is_empty() && rule.eligible.iter().all(|p| valid(p)),
                "invalid reviewer seat"
            );
        }
        charter.ruling.validate()?;
        Ok(Self {
            charter,
            epoch: 0,
            nominations: BTreeMap::new(),
            assignments: BTreeMap::new(),
            vote: None,
            decided: false,
        })
    }

    pub fn manager(&self) -> &str {
        &self.charter.manager
    }
    pub fn writer(&self) -> &str {
        &self.charter.writer
    }
    pub fn head(&self) -> &str {
        &self.charter.head
    }
    pub fn epoch(&self) -> u64 {
        self.epoch
    }
    pub fn decided(&self) -> bool {
        self.decided
    }

    /// Unassigned seats in stable order. A nomination does not fill a seat.
    pub fn vacancies(&self) -> Vec<&str> {
        self.charter
            .seats
            .keys()
            .filter(|s| !self.assignments.contains_key(*s))
            .map(String::as_str)
            .collect()
    }

    /// Assigned seats still awaiting acknowledgement, with the assignee.
    pub fn pending(&self) -> Vec<(&str, &str)> {
        self.assignments
            .iter()
            .filter(|(_, a)| !a.accepted)
            .map(|(seat, a)| (seat.as_str(), a.member.as_str()))
            .collect()
    }

    pub fn ready(&self) -> bool {
        self.vote.as_ref() == Some(&self.charter.ruling)
            && self.charter.ruling.assignee.is_some()
            && !self.charter.seats.is_empty()
            && self.charter.seats.iter().all(|(seat, rule)| {
                self.assignments.get(seat).is_some_and(|a| {
                    a.accepted
                        && a.review.as_deref() == Some(self.head())
                        && (!rule.requires_cuda || a.cuda.as_deref() == Some(self.head()))
                })
            })
    }

    fn check_manager(&self, actor: &str, epoch: u64) -> Result<()> {
        ensure!(
            actor == self.manager() && epoch == self.epoch,
            "stale or unauthorized manager"
        );
        Ok(())
    }

    fn check_candidate(&self, seat: &str, candidate: &str) -> Result<()> {
        let rule = self.charter.seats.get(seat).context("unknown seat")?;
        ensure!(!self.assignments.contains_key(seat), "seat is occupied");
        ensure!(rule.eligible.contains(candidate), "ineligible candidate");
        ensure!(
            !self.assignments.values().any(|a| a.member == candidate),
            "reviewers must be distinct"
        );
        Ok(())
    }

    fn member(&mut self, seat: &str, actor: &str) -> Result<&mut Assignment> {
        self.assignments
            .get_mut(seat)
            .filter(|a| a.member == actor)
            .context("actor does not hold this seat")
    }

    /// Return a new snapshot or leave the original unchanged on rejection.
    pub fn apply(&self, actor: &str, command: Command) -> Result<Self> {
        use Command::*;
        let mut next = self.clone();
        match command {
            Nominate { seat, candidate } => {
                ensure!(
                    actor == self.manager() || self.charter.nominators.contains(actor),
                    "not authorized to nominate"
                );
                self.check_candidate(&seat, &candidate)?;
                ensure!(
                    next.nominations.entry(seat).or_default().insert(candidate),
                    "already nominated"
                );
            }
            Assign {
                seat,
                candidate,
                epoch,
            } => {
                self.check_manager(actor, epoch)?;
                self.check_candidate(&seat, &candidate)?;
                next.nominations.remove(&seat);
                for candidates in next.nominations.values_mut() {
                    candidates.remove(&candidate);
                }
                next.assignments.insert(
                    seat,
                    Assignment {
                        member: candidate,
                        accepted: false,
                        review: None,
                        cuda: None,
                    },
                );
            }
            Accept { seat } => {
                let member = next.member(&seat, actor)?;
                ensure!(!member.accepted, "already accepted");
                member.accepted = true;
            }
            Decline { seat } => {
                next.member(&seat, actor)?;
                next.assignments.remove(&seat);
                next.decided = false;
            }
            Handover { manager, epoch } => {
                self.check_manager(actor, epoch)?;
                ensure!(
                    valid(&manager) && manager != self.manager(),
                    "invalid successor"
                );
                next.epoch = epoch.checked_add(1).context("manager epoch exhausted")?;
                next.charter.manager = manager;
                next.decided = false;
            }
            Push { head } => {
                ensure!(
                    actor == self.writer(),
                    "only the writer can update the head"
                );
                ensure!(
                    valid(&head) && head != self.head(),
                    "invalid or unchanged head"
                );
                next.charter.head = head;
                // A force-push back to a previous head must not revive old evidence.
                for member in next.assignments.values_mut() {
                    member.review = None;
                    member.cuda = None;
                }
                next.decided = false;
            }
            Revise { ruling } => {
                ensure!(
                    actor == self.writer(),
                    "only the writer can update the ruling"
                );
                ruling.validate()?;
                ensure!(
                    ruling.issue == self.charter.ruling.issue
                        && ruling.generation > self.charter.ruling.generation,
                    "stale or unrelated ruling"
                );
                next.charter.ruling = ruling;
                next.vote = None;
                next.decided = false;
            }
            Agree { ruling } => {
                ensure!(
                    ruling == self.charter.ruling && ruling.assignee.as_deref() == Some(actor),
                    "stale vote or wrong assignee"
                );
                ensure!(self.vote.is_none(), "already agreed");
                next.vote = Some(ruling);
            }
            Review { seat, head } => {
                ensure!(head == self.head(), "stale review");
                let member = next.member(&seat, actor)?;
                ensure!(
                    member.accepted && member.review.is_none(),
                    "review not expected"
                );
                member.review = Some(head);
            }
            Verify { seat, head } => {
                ensure!(head == self.head(), "stale CUDA run");
                ensure!(
                    self.charter
                        .seats
                        .get(&seat)
                        .is_some_and(|rule| rule.requires_cuda),
                    "seat has no CUDA grant"
                );
                let member = next.member(&seat, actor)?;
                ensure!(
                    member.accepted && member.cuda.is_none(),
                    "CUDA run not expected"
                );
                member.cuda = Some(head);
            }
            Decide { epoch } => {
                self.check_manager(actor, epoch)?;
                ensure!(!self.decided && self.ready(), "decision not ready");
                next.decided = true;
            }
        }
        Ok(next)
    }
}

/// State of one logical effect under one writer. The host persists InFlight
/// before attempting a send. An old receipt must be matched to that exact
/// effect by the provider adapter, even after an intervening revision change.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Dispatch {
    #[default]
    Free,
    InFlight,
    NotSent,
    Unknown,
    Confirmed {
        receipt: String,
    },
    Manual,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum DispatchAction {
    Reserve { observed_revision: u64 },
    Restart,
    RejectBeforeSend,
    Uncertain,
    Confirm { receipt: String },
    Escalate,
}

impl Dispatch {
    /// Only a fresh reservation grants a send. Unknown and manual outcomes
    /// never re-enable it, including when no remote result is visible.
    pub fn apply(&self, action: DispatchAction, current_revision: u64) -> Result<Self> {
        use DispatchAction::*;
        Ok(match (self, action) {
            (Self::Free, Reserve { observed_revision }) => {
                ensure!(
                    observed_revision == current_revision,
                    "stale dispatch basis"
                );
                Self::InFlight
            }
            (Self::InFlight, RejectBeforeSend) => Self::NotSent,
            (Self::InFlight, Restart | Uncertain) => Self::Unknown,
            (_, Restart) => self.clone(),
            (Self::InFlight | Self::Unknown, Confirm { receipt }) => {
                ensure!(valid(&receipt), "missing receipt");
                Self::Confirmed { receipt }
            }
            (Self::Unknown, Escalate) => Self::Manual,
            _ => bail!("invalid dispatch transition"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{Command::*, DispatchAction::*, *};

    const MEMBERS: [(&str, &str); 3] = [("gpu", "a"), ("two", "b"), ("three", "c")];

    fn ruling() -> Ruling {
        Ruling {
            issue: "issue".into(),
            generation: 0,
            proposal: "comment-v1".into(),
            assignee: Some("pi".into()),
        }
    }

    fn initial() -> Campaign {
        Campaign::new(Charter {
            manager: "m".into(),
            writer: "w".into(),
            nominators: ["n".into()].into(),
            seats: MEMBERS
                .into_iter()
                .map(|(seat, _)| {
                    (
                        seat.into(),
                        SeatRule {
                            eligible: ["a".into(), "b".into(), "c".into()].into(),
                            requires_cuda: seat == "gpu",
                        },
                    )
                })
                .collect(),
            head: "v1".into(),
            ruling: ruling(),
        })
        .unwrap()
    }

    fn assign(seat: &str, candidate: &str, epoch: u64) -> Command {
        Assign {
            seat: seat.into(),
            candidate: candidate.into(),
            epoch,
        }
    }

    fn reviewed(mut c: Campaign) -> Campaign {
        for (seat, actor) in MEMBERS {
            c = c
                .apply(
                    actor,
                    Review {
                        seat: seat.into(),
                        head: c.head().into(),
                    },
                )
                .unwrap();
        }
        c
    }

    fn ready() -> Campaign {
        let mut c = initial().apply("pi", Agree { ruling: ruling() }).unwrap();
        for (seat, actor) in MEMBERS {
            c = c
                .apply("m", assign(seat, actor, 0))
                .unwrap()
                .apply(actor, Accept { seat: seat.into() })
                .unwrap();
        }
        let c = reviewed(c);
        assert!(!c.ready());
        let c = c
            .apply(
                "a",
                Verify {
                    seat: "gpu".into(),
                    head: "v1".into(),
                },
            )
            .unwrap();
        assert!(c.ready());
        c
    }

    #[test]
    fn nominations_do_not_grant_authority_or_acceptance() {
        let nomination = Nominate {
            seat: "gpu".into(),
            candidate: "a".into(),
        };
        assert!(initial().apply("outsider", nomination.clone()).is_err());
        let c = initial().apply("n", nomination).unwrap();
        assert_eq!(c.vacancies().len(), 3);
        assert!(c.apply("n", assign("gpu", "a", 0)).is_err());
        assert!(c.apply("m", assign("gpu", "outsider", 0)).is_err());
        let c = c.apply("m", assign("gpu", "a", 0)).unwrap();
        assert_eq!(c.pending(), [("gpu", "a")]);
        assert!(c.apply("m", assign("two", "a", 0)).is_err());
        assert!(c.apply("b", Accept { seat: "gpu".into() }).is_err());
        assert!(c
            .apply(
                "a",
                Review {
                    seat: "gpu".into(),
                    head: "v1".into()
                }
            )
            .is_err());
        let c = c.apply("a", Decline { seat: "gpu".into() }).unwrap();
        assert_eq!(c.vacancies().len(), 3);
    }

    #[test]
    fn manager_at_assignment_even_after_transfer_back() {
        let c = initial()
            .apply(
                "m",
                Handover {
                    manager: "m2".into(),
                    epoch: 0,
                },
            )
            .unwrap();
        assert!(c.apply("m", assign("gpu", "a", 0)).is_err());
        assert!(c.apply("m", assign("gpu", "a", 1)).is_err());
        let c = c
            .apply(
                "m2",
                Handover {
                    manager: "m".into(),
                    epoch: 1,
                },
            )
            .unwrap();
        assert!(c.apply("m", assign("gpu", "a", 0)).is_err());
        assert!(c.apply("m", assign("gpu", "a", 2)).is_ok());
    }

    #[test]
    fn three_new_reviews_still_need_new_cuda_evidence() {
        let c = ready().apply("m", Decide { epoch: 0 }).unwrap();
        assert!(c.decided());
        let c = reviewed(c.apply("w", Push { head: "v2".into() }).unwrap());
        assert!(!c.decided());
        assert!(c.apply("m", Decide { epoch: 0 }).is_err());
        assert!(c
            .apply(
                "a",
                Verify {
                    seat: "gpu".into(),
                    head: "v1".into()
                }
            )
            .is_err());
        assert!(c
            .apply(
                "b",
                Verify {
                    seat: "two".into(),
                    head: "v2".into()
                }
            )
            .is_err());
        let c = c
            .apply(
                "a",
                Verify {
                    seat: "gpu".into(),
                    head: "v2".into(),
                },
            )
            .unwrap();
        let restored: Campaign = serde_json::from_str(&serde_json::to_string(&c).unwrap()).unwrap();
        assert_eq!(c, restored);
        assert!(restored.apply("m", Decide { epoch: 0 }).unwrap().decided());
    }

    #[test]
    fn votes_must_cover_the_current_assignee_and_proposal() {
        let revised = Ruling {
            generation: 1,
            proposal: "comment-v2".into(),
            assignee: Some("pi2".into()),
            ..ruling()
        };
        let c = ready()
            .apply(
                "w",
                Revise {
                    ruling: revised.clone(),
                },
            )
            .unwrap();
        assert!(c.apply("m", Decide { epoch: 0 }).is_err());
        assert!(c.apply("pi", Agree { ruling: ruling() }).is_err());
        assert!(c
            .apply(
                "pi",
                Agree {
                    ruling: revised.clone()
                }
            )
            .is_err());
        let c = c.apply("pi2", Agree { ruling: revised }).unwrap();
        assert!(c.ready());
        let unassigned = Ruling {
            generation: 2,
            assignee: None,
            ..ruling()
        };
        let c = c
            .apply(
                "w",
                Revise {
                    ruling: unassigned.clone(),
                },
            )
            .unwrap();
        assert!(!c.ready());
        assert!(c.apply("pi2", Agree { ruling: unassigned }).is_err());
    }

    #[test]
    fn dispatch_revalidates_and_does_not_retry_after_lost_ack_or_crash() {
        let reserve = Reserve {
            observed_revision: 3,
        };
        let confirm = Confirm {
            receipt: "receipt".into(),
        };
        assert!(Dispatch::Free.apply(reserve.clone(), 4).is_err());
        let sending = Dispatch::Free.apply(reserve.clone(), 3).unwrap();
        assert!(sending.apply(reserve.clone(), 3).is_err());
        let confirmed = sending.apply(confirm.clone(), 3).unwrap();
        for action in [Uncertain, Restart] {
            let unknown = sending.apply(action, 4).unwrap();
            assert_eq!(unknown, Dispatch::Unknown);
            assert!(unknown
                .apply(
                    Confirm {
                        receipt: String::new()
                    },
                    4
                )
                .is_err());
            assert_eq!(unknown.apply(confirm.clone(), 4).unwrap(), confirmed);
            let manual = unknown.apply(Escalate, 4).unwrap();
            for state in [&unknown, &confirmed, &manual] {
                let restored = state.apply(Restart, 4).unwrap();
                assert_eq!(&restored, state);
                assert!(restored
                    .apply(
                        Reserve {
                            observed_revision: 4
                        },
                        4
                    )
                    .is_err());
            }
        }
    }
}

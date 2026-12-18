//! Pure lifecycle decisions: given what a provider said, what happens to a cash-out and its
//! money. No I/O; `crate::cashouts` applies each decision inside one database transaction.
//!
//! The rules that keep money safe live here and nowhere else:
//! - only a definite answer moves money (consume or release);
//! - an unknown outcome holds the amount;
//! - an unkeyed attempt with an unknown outcome is never resent;
//! - a keyed attempt is resent only under the same reference, after the provider said it holds
//!   no transfer under it on enough spaced reads.

use crate::config::WorkerDefects;
use crate::domain::{CashoutState, Identity};

/// How a provider attempt ended, as the stored history names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttemptEnd {
    /// A reply was read and understood.
    Response,
    /// The deadline passed before a reply.
    Timeout,
    /// The connection broke after the request may have been delivered.
    ConnectionLost,
    /// The provider answered with a server error.
    ErrorStatus,
    /// The reply could not be interpreted, or did not echo the request.
    InvalidResponse,
}

impl AttemptEnd {
    /// Stored name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Response => "response",
            Self::Timeout => "timeout",
            Self::ConnectionLost => "connection_lost",
            Self::ErrorStatus => "error_status",
            Self::InvalidResponse => "invalid_response",
        }
    }
}

/// Whether a refused attempt can be sent again without risk of a second payment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// The money-moving request was never accepted: credentials, rate limits, or a preparatory
    /// step failed. The provider did not act.
    NothingSent,
    /// The provider definitely refused this cash-out.
    Final,
}

/// What one provider attempt produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttemptOutcome {
    /// The provider completed the cash-out.
    Confirmed {
        /// The provider's identifier for the effect, when it gives one.
        effect_id: Option<String>,
    },
    /// The provider accepted a keyed transfer that is not final yet.
    Pending {
        /// The provider's identifier for the effect.
        effect_id: Option<String>,
    },
    /// The provider refused.
    Refused(Refusal),
    /// Nobody knows whether the provider acted.
    Unknown(AttemptEnd),
}

/// What a keyed status lookup found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StatusReading {
    /// The transfer completed.
    Paid {
        /// The provider's identifier for the effect.
        effect_id: Option<String>,
    },
    /// The transfer exists and is not final.
    Pending,
    /// The transfer failed or was abandoned before paying.
    Failed,
    /// The transfer was paid and then returned.
    Reversed,
    /// The provider holds no transfer under the reference.
    NotFound,
}

/// The money movement a decision makes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Money {
    /// Reserve to paid out.
    Consume,
    /// Reserve back to the wallet.
    Release,
}

/// What to do with a cash-out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// Move the money and finish in `state`.
    Settle {
        /// The movement.
        money: Money,
        /// The terminal state.
        state: CashoutState,
    },
    /// Keep the amount held in `state`. `recheck` asks for a status read later.
    Hold {
        /// The state to hold in.
        state: CashoutState,
        /// Whether the worker reads the provider again after the check delay.
        recheck: bool,
    },
    /// Send again after the retry delay. `rotate_reference` is only ever true under the
    /// fresh-key defect.
    Resend {
        /// Whether the next attempt uses a new provider reference.
        rotate_reference: bool,
    },
}

/// What a decision about an attempt needs to know.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AttemptContext {
    /// Whether the rail is keyed.
    pub identity: Identity,
    /// Attempts made so far, including the one just ended.
    pub attempts: u32,
    /// The most attempts allowed.
    pub max_attempts: u32,
    /// Whether any earlier attempt ended unknown or was recovered.
    pub ever_unknown: bool,
    /// Seeded defects.
    pub defects: WorkerDefects,
}

const REVIEW: Decision = Decision::Hold {
    state: CashoutState::ReviewRequired,
    recheck: false,
};

/// Decides what follows a provider attempt.
#[must_use]
pub fn after_attempt(context: AttemptContext, outcome: &AttemptOutcome) -> Decision {
    match outcome {
        AttemptOutcome::Confirmed { .. } => Decision::Settle {
            money: Money::Consume,
            state: CashoutState::Succeeded,
        },
        AttemptOutcome::Pending { .. } => Decision::Hold {
            state: CashoutState::ProviderPending,
            recheck: true,
        },
        AttemptOutcome::Refused(Refusal::NothingSent)
            if context.attempts < context.max_attempts =>
        {
            Decision::Resend {
                rotate_reference: false,
            }
        }
        AttemptOutcome::Refused(Refusal::NothingSent) => REVIEW,
        // An earlier attempt may exist at the provider; a refusal of this one proves nothing
        // about it, so the amount stays held for a person.
        AttemptOutcome::Refused(Refusal::Final) if context.ever_unknown => REVIEW,
        AttemptOutcome::Refused(Refusal::Final) => Decision::Settle {
            money: Money::Release,
            state: CashoutState::Failed,
        },
        AttemptOutcome::Unknown(_) => after_unknown(context),
    }
}

/// Decides what follows an attempt found in flight after its lease expired: its outcome is
/// unknown, exactly as if the reply had been lost.
#[must_use]
pub fn after_recovery(context: AttemptContext) -> Decision {
    after_unknown(context)
}

fn after_unknown(context: AttemptContext) -> Decision {
    if context.defects.release_on_unknown {
        return Decision::Settle {
            money: Money::Release,
            state: CashoutState::Failed,
        };
    }
    match context.identity {
        // The defect is the realistic plain resend: the same request again, as a careless retry
        // loop would send it. An unkeyed rail has no reference to rotate.
        Identity::Unkeyed
            if context.defects.retry_unkeyed && context.attempts < context.max_attempts =>
        {
            Decision::Resend {
                rotate_reference: false,
            }
        }
        Identity::Unkeyed => Decision::Hold {
            state: CashoutState::Parked,
            recheck: false,
        },
        Identity::Keyed
            if context.defects.fresh_key_per_retry && context.attempts < context.max_attempts =>
        {
            Decision::Resend {
                rotate_reference: true,
            }
        }
        Identity::Keyed => Decision::Hold {
            state: CashoutState::OutcomeUnknown,
            recheck: true,
        },
    }
}

/// What a reply that arrives after its attempt was recovered needs to know.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LateReplyContext {
    /// The state the recovery left the cash-out in.
    pub state: CashoutState,
    /// Whether the rail is keyed.
    pub identity: Identity,
    /// Whether an attempt before this one ended unknown or was recovered.
    pub earlier_unknown: bool,
}

/// Whether a definite reply contradicts a terminal state: paid after it was settled as not paid,
/// or refused after it was settled as paid.
#[must_use]
pub const fn late_reply_contradicts(state: CashoutState, outcome: &AttemptOutcome) -> bool {
    matches!(
        (state, outcome),
        (
            CashoutState::Failed | CashoutState::Reversed,
            AttemptOutcome::Confirmed { .. }
        ) | (
            CashoutState::Succeeded,
            AttemptOutcome::Refused(Refusal::Final)
        )
    )
}

/// Decides what a definite reply does when it arrives after its attempt was recovered as unknown.
/// It is applied when it is consistent with the hold the recovery made: no later attempt was
/// sent and nothing settled the cash-out since. A reply that contradicts how the cash-out was
/// settled since holds it for a person without moving money. Returns `None` when the reply
/// changes nothing.
#[must_use]
pub fn after_late_reply(context: LateReplyContext, outcome: &AttemptOutcome) -> Option<Decision> {
    if late_reply_contradicts(context.state, outcome) {
        return Some(REVIEW);
    }
    let held_by_recovery = match context.identity {
        Identity::Unkeyed => context.state == CashoutState::Parked,
        Identity::Keyed => context.state == CashoutState::OutcomeUnknown,
    };
    if !held_by_recovery {
        return None;
    }
    match outcome {
        AttemptOutcome::Confirmed { .. } => Some(Decision::Settle {
            money: Money::Consume,
            state: CashoutState::Succeeded,
        }),
        AttemptOutcome::Pending { .. } if context.identity == Identity::Keyed => {
            Some(Decision::Hold {
                state: CashoutState::ProviderPending,
                recheck: true,
            })
        }
        // An earlier attempt may exist at the provider; this refusal proves nothing about it.
        AttemptOutcome::Refused(Refusal::Final) if context.earlier_unknown => Some(REVIEW),
        AttemptOutcome::Refused(Refusal::Final) => Some(Decision::Settle {
            money: Money::Release,
            state: CashoutState::Failed,
        }),
        AttemptOutcome::Pending { .. }
        | AttemptOutcome::Refused(Refusal::NothingSent)
        | AttemptOutcome::Unknown(_) => None,
    }
}

/// What a decision about a status reading needs to know.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatusContext {
    /// The cash-out's state when the reading was taken.
    pub state: CashoutState,
    /// Attempts made so far.
    pub attempts: u32,
    /// The most attempts allowed.
    pub max_attempts: u32,
    /// Not-found reads so far, including this one when it is one.
    pub not_found_reads: u32,
    /// Spaced not-found reads required before a resend.
    pub required_not_found_reads: u32,
    /// Seeded defects.
    pub defects: WorkerDefects,
}

/// Decides what follows a keyed status reading of an unresolved cash-out.
#[must_use]
pub fn after_status(context: StatusContext, reading: &StatusReading) -> Decision {
    match reading {
        StatusReading::Paid { .. } => Decision::Settle {
            money: Money::Consume,
            state: CashoutState::Succeeded,
        },
        StatusReading::Failed => Decision::Settle {
            money: Money::Release,
            state: CashoutState::Failed,
        },
        StatusReading::Reversed => Decision::Settle {
            money: Money::Release,
            state: CashoutState::Reversed,
        },
        StatusReading::Pending => Decision::Hold {
            state: CashoutState::ProviderPending,
            recheck: true,
        },
        // A pending transfer the provider can no longer find is not safe to resend.
        StatusReading::NotFound if context.state == CashoutState::ProviderPending => REVIEW,
        StatusReading::NotFound if context.not_found_reads < context.required_not_found_reads => {
            Decision::Hold {
                state: context.state,
                recheck: true,
            }
        }
        StatusReading::NotFound if context.attempts < context.max_attempts => Decision::Resend {
            rotate_reference: context.defects.fresh_key_per_retry,
        },
        StatusReading::NotFound => REVIEW,
    }
}

/// What a provider notification reported about a keyed transfer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Notification {
    /// `transfer.success`.
    Paid {
        /// The provider's identifier for the effect.
        effect_id: Option<String>,
    },
    /// `transfer.failed`.
    Failed,
    /// `transfer.reversed`.
    Reversed,
}

/// What a notification does to a cash-out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotificationDecision {
    /// Settle as a status reading would.
    Apply(Decision),
    /// A paid cash-out was reversed: return its money to the wallet.
    ReverseConsumed,
    /// An attempt is in flight; its own reply or the next status read settles it.
    ObservedInFlight,
    /// Already in the state the notification reports.
    Duplicate,
    /// The notification contradicts a terminal state: hold for a person.
    Contradiction,
}

/// Decides what a provider notification does in `state`.
#[must_use]
pub fn after_notification(
    state: CashoutState,
    notification: &Notification,
) -> NotificationDecision {
    match (state, notification) {
        (CashoutState::Submitting, _) => NotificationDecision::ObservedInFlight,
        (
            CashoutState::OutcomeUnknown | CashoutState::ProviderPending,
            Notification::Paid { .. },
        ) => NotificationDecision::Apply(Decision::Settle {
            money: Money::Consume,
            state: CashoutState::Succeeded,
        }),
        (CashoutState::OutcomeUnknown | CashoutState::ProviderPending, Notification::Failed) => {
            NotificationDecision::Apply(Decision::Settle {
                money: Money::Release,
                state: CashoutState::Failed,
            })
        }
        (CashoutState::OutcomeUnknown | CashoutState::ProviderPending, Notification::Reversed) => {
            NotificationDecision::Apply(Decision::Settle {
                money: Money::Release,
                state: CashoutState::Reversed,
            })
        }
        (CashoutState::Succeeded, Notification::Paid { .. })
        | (CashoutState::Failed, Notification::Failed)
        | (CashoutState::Reversed, Notification::Reversed | Notification::Paid { .. }) => {
            NotificationDecision::Duplicate
        }
        (CashoutState::Succeeded, Notification::Reversed) => NotificationDecision::ReverseConsumed,
        (CashoutState::Queued | CashoutState::Parked | CashoutState::ReviewRequired, _)
        | (CashoutState::Succeeded, Notification::Failed)
        | (CashoutState::Failed, Notification::Paid { .. } | Notification::Reversed)
        | (CashoutState::Reversed, Notification::Failed) => NotificationDecision::Contradiction,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn attempt(identity: Identity) -> AttemptContext {
        AttemptContext {
            identity,
            attempts: 1,
            max_attempts: 5,
            ever_unknown: false,
            defects: WorkerDefects::default(),
        }
    }

    fn status(state: CashoutState, not_found_reads: u32) -> StatusContext {
        StatusContext {
            state,
            attempts: 1,
            max_attempts: 5,
            not_found_reads,
            required_not_found_reads: 2,
            defects: WorkerDefects::default(),
        }
    }

    const ENDS: [AttemptEnd; 4] = [
        AttemptEnd::Timeout,
        AttemptEnd::ConnectionLost,
        AttemptEnd::ErrorStatus,
        AttemptEnd::InvalidResponse,
    ];

    #[test]
    fn unknown_unkeyed_attempt_is_parked_never_resent() {
        for end in ENDS {
            let decision = after_attempt(attempt(Identity::Unkeyed), &AttemptOutcome::Unknown(end));
            assert_eq!(
                decision,
                Decision::Hold {
                    state: CashoutState::Parked,
                    recheck: false
                },
                "{end:?}"
            );
        }
        assert_eq!(
            after_recovery(attempt(Identity::Unkeyed)),
            Decision::Hold {
                state: CashoutState::Parked,
                recheck: false
            }
        );
    }

    #[test]
    fn unknown_keyed_attempt_holds_and_reconciles() {
        for end in ENDS {
            let decision = after_attempt(attempt(Identity::Keyed), &AttemptOutcome::Unknown(end));
            assert_eq!(
                decision,
                Decision::Hold {
                    state: CashoutState::OutcomeUnknown,
                    recheck: true
                },
                "{end:?}"
            );
        }
    }

    #[test]
    fn unknown_never_releases() {
        for identity in [Identity::Keyed, Identity::Unkeyed] {
            for end in ENDS {
                let decision = after_attempt(attempt(identity), &AttemptOutcome::Unknown(end));
                assert!(
                    !matches!(decision, Decision::Settle { .. }),
                    "{identity:?} {end:?}"
                );
            }
        }
    }

    #[test]
    fn final_refusal_releases_only_without_an_earlier_unknown() {
        let first = after_attempt(
            attempt(Identity::Keyed),
            &AttemptOutcome::Refused(Refusal::Final),
        );
        assert_eq!(
            first,
            Decision::Settle {
                money: Money::Release,
                state: CashoutState::Failed
            }
        );
        let after_unknown = AttemptContext {
            ever_unknown: true,
            ..attempt(Identity::Keyed)
        };
        assert_eq!(
            after_attempt(after_unknown, &AttemptOutcome::Refused(Refusal::Final)),
            REVIEW
        );
    }

    #[test]
    fn nothing_sent_retries_until_the_attempt_limit() {
        let outcome = AttemptOutcome::Refused(Refusal::NothingSent);
        assert_eq!(
            after_attempt(attempt(Identity::Unkeyed), &outcome),
            Decision::Resend {
                rotate_reference: false
            }
        );
        let exhausted = AttemptContext {
            attempts: 5,
            ..attempt(Identity::Unkeyed)
        };
        assert_eq!(after_attempt(exhausted, &outcome), REVIEW);
    }

    #[test]
    fn keyed_resend_needs_spaced_not_found_reads() {
        assert_eq!(
            after_status(
                status(CashoutState::OutcomeUnknown, 1),
                &StatusReading::NotFound
            ),
            Decision::Hold {
                state: CashoutState::OutcomeUnknown,
                recheck: true
            }
        );
        assert_eq!(
            after_status(
                status(CashoutState::OutcomeUnknown, 2),
                &StatusReading::NotFound
            ),
            Decision::Resend {
                rotate_reference: false
            }
        );
        let exhausted = StatusContext {
            attempts: 5,
            ..status(CashoutState::OutcomeUnknown, 2)
        };
        assert_eq!(after_status(exhausted, &StatusReading::NotFound), REVIEW);
    }

    #[test]
    fn pending_transfer_that_vanishes_goes_to_review() {
        assert_eq!(
            after_status(
                status(CashoutState::ProviderPending, 2),
                &StatusReading::NotFound
            ),
            REVIEW
        );
    }

    fn late(state: CashoutState, identity: Identity, earlier_unknown: bool) -> LateReplyContext {
        LateReplyContext {
            state,
            identity,
            earlier_unknown,
        }
    }

    #[test]
    fn late_definite_reply_settles_a_recovery_hold() {
        let confirmed = AttemptOutcome::Confirmed { effect_id: None };
        let refused = AttemptOutcome::Refused(Refusal::Final);
        assert_eq!(
            after_late_reply(
                late(CashoutState::Parked, Identity::Unkeyed, false),
                &confirmed
            ),
            Some(Decision::Settle {
                money: Money::Consume,
                state: CashoutState::Succeeded
            })
        );
        assert_eq!(
            after_late_reply(
                late(CashoutState::Parked, Identity::Unkeyed, false),
                &refused
            ),
            Some(Decision::Settle {
                money: Money::Release,
                state: CashoutState::Failed
            })
        );
        assert_eq!(
            after_late_reply(
                late(CashoutState::Parked, Identity::Unkeyed, true),
                &refused
            ),
            Some(REVIEW),
            "an earlier unknown attempt keeps the amount held"
        );
        assert_eq!(
            after_late_reply(
                late(CashoutState::OutcomeUnknown, Identity::Keyed, false),
                &AttemptOutcome::Pending { effect_id: None }
            ),
            Some(Decision::Hold {
                state: CashoutState::ProviderPending,
                recheck: true
            })
        );
    }

    #[test]
    fn late_reply_contradicting_a_settlement_goes_to_review() {
        let confirmed = AttemptOutcome::Confirmed { effect_id: None };
        let refused = AttemptOutcome::Refused(Refusal::Final);
        for state in [CashoutState::Failed, CashoutState::Reversed] {
            assert_eq!(
                after_late_reply(late(state, Identity::Unkeyed, false), &confirmed),
                Some(REVIEW),
                "{state:?}"
            );
        }
        assert_eq!(
            after_late_reply(
                late(CashoutState::Succeeded, Identity::Unkeyed, false),
                &refused
            ),
            Some(REVIEW)
        );
        assert_eq!(
            after_late_reply(
                late(CashoutState::Failed, Identity::Unkeyed, false),
                &refused
            ),
            None,
            "agreeing with the settlement changes nothing"
        );
    }

    #[test]
    fn late_reply_inconsistent_with_the_hold_changes_nothing() {
        let confirmed = AttemptOutcome::Confirmed { effect_id: None };
        for state in [
            CashoutState::Queued,
            CashoutState::Submitting,
            CashoutState::ReviewRequired,
            CashoutState::Succeeded,
            CashoutState::ProviderPending,
        ] {
            assert_eq!(
                after_late_reply(late(state, Identity::Unkeyed, false), &confirmed),
                None,
                "{state:?}"
            );
        }
        assert_eq!(
            after_late_reply(
                late(CashoutState::Parked, Identity::Unkeyed, false),
                &AttemptOutcome::Unknown(AttemptEnd::Timeout)
            ),
            None
        );
        assert_eq!(
            after_late_reply(
                late(CashoutState::Parked, Identity::Unkeyed, false),
                &AttemptOutcome::Refused(Refusal::NothingSent)
            ),
            None
        );
    }

    #[test]
    fn notifications_are_monotonic() {
        let paid = Notification::Paid { effect_id: None };
        assert_eq!(
            after_notification(CashoutState::Succeeded, &paid),
            NotificationDecision::Duplicate
        );
        assert_eq!(
            after_notification(CashoutState::Failed, &paid),
            NotificationDecision::Contradiction
        );
        assert_eq!(
            after_notification(CashoutState::Parked, &paid),
            NotificationDecision::Contradiction
        );
        assert_eq!(
            after_notification(CashoutState::Submitting, &paid),
            NotificationDecision::ObservedInFlight
        );
        assert_eq!(
            after_notification(CashoutState::Succeeded, &Notification::Reversed),
            NotificationDecision::ReverseConsumed
        );
    }

    #[test]
    fn defects_change_exactly_their_rule() {
        let retry = WorkerDefects {
            retry_unkeyed: true,
            ..WorkerDefects::default()
        };
        let context = AttemptContext {
            defects: retry,
            ..attempt(Identity::Unkeyed)
        };
        assert_eq!(
            after_attempt(
                context,
                &AttemptOutcome::Unknown(AttemptEnd::ConnectionLost)
            ),
            Decision::Resend {
                rotate_reference: false
            },
            "the defect resends the same request; it does not pose as a new withdrawal"
        );
        let release = WorkerDefects {
            release_on_unknown: true,
            ..WorkerDefects::default()
        };
        let context = AttemptContext {
            defects: release,
            ..attempt(Identity::Keyed)
        };
        assert_eq!(
            after_attempt(context, &AttemptOutcome::Unknown(AttemptEnd::Timeout)),
            Decision::Settle {
                money: Money::Release,
                state: CashoutState::Failed
            }
        );
        let fresh = WorkerDefects {
            fresh_key_per_retry: true,
            ..WorkerDefects::default()
        };
        let context = AttemptContext {
            defects: fresh,
            ..attempt(Identity::Keyed)
        };
        assert_eq!(
            after_attempt(
                context,
                &AttemptOutcome::Unknown(AttemptEnd::ConnectionLost)
            ),
            Decision::Resend {
                rotate_reference: true
            }
        );
        let context = StatusContext {
            defects: fresh,
            ..status(CashoutState::OutcomeUnknown, 2)
        };
        assert_eq!(
            after_status(context, &StatusReading::NotFound),
            Decision::Resend {
                rotate_reference: true
            }
        );
    }
}

#[cfg(test)]
mod properties {
    //! Generated checks of the money rules: single decisions over any context, and whole runs of
    //! the state machine over any sequence of provider answers.

    use proptest::prelude::*;

    use super::*;

    fn identity() -> impl Strategy<Value = Identity> {
        prop_oneof![Just(Identity::Keyed), Just(Identity::Unkeyed)]
    }

    fn end() -> impl Strategy<Value = AttemptEnd> {
        prop_oneof![
            Just(AttemptEnd::Response),
            Just(AttemptEnd::Timeout),
            Just(AttemptEnd::ConnectionLost),
            Just(AttemptEnd::ErrorStatus),
            Just(AttemptEnd::InvalidResponse),
        ]
    }

    fn outcome() -> impl Strategy<Value = AttemptOutcome> {
        prop_oneof![
            Just(AttemptOutcome::Confirmed { effect_id: None }),
            Just(AttemptOutcome::Pending { effect_id: None }),
            Just(AttemptOutcome::Refused(Refusal::NothingSent)),
            Just(AttemptOutcome::Refused(Refusal::Final)),
            end().prop_map(AttemptOutcome::Unknown),
        ]
    }

    fn reading() -> impl Strategy<Value = StatusReading> {
        prop_oneof![
            Just(StatusReading::Paid { effect_id: None }),
            Just(StatusReading::Pending),
            Just(StatusReading::Failed),
            Just(StatusReading::Reversed),
            Just(StatusReading::NotFound),
        ]
    }

    /// One provider answer the worker may receive next.
    #[derive(Debug, Clone)]
    enum Answer {
        /// The reply to a send.
        Attempt(AttemptOutcome),
        /// A keyed status read.
        Status(StatusReading),
    }

    fn answer() -> impl Strategy<Value = Answer> {
        prop_oneof![
            outcome().prop_map(Answer::Attempt),
            reading().prop_map(Answer::Status),
        ]
    }

    /// A cash-out driven only through the decision functions, with what the money rules need.
    #[derive(Debug)]
    struct Run {
        identity: Identity,
        state: CashoutState,
        attempts: u32,
        ever_unknown: bool,
        not_found_reads: u32,
        settled: Option<Money>,
        sends_after_unknown_unkeyed: u32,
        reference_rotations: u32,
    }

    const MAX_ATTEMPTS: u32 = 4;
    const REQUIRED_NOT_FOUND: u32 = 2;

    impl Run {
        fn new(identity: Identity) -> Self {
            Self {
                identity,
                state: CashoutState::Queued,
                attempts: 0,
                ever_unknown: false,
                not_found_reads: 0,
                settled: None,
                sends_after_unknown_unkeyed: 0,
                reference_rotations: 0,
            }
        }

        fn step(&mut self, answer: &Answer) {
            let decision = match answer {
                Answer::Attempt(outcome) if self.state == CashoutState::Queued => {
                    if self.identity == Identity::Unkeyed && self.ever_unknown {
                        self.sends_after_unknown_unkeyed += 1;
                    }
                    self.attempts += 1;
                    let context = AttemptContext {
                        identity: self.identity,
                        attempts: self.attempts,
                        max_attempts: MAX_ATTEMPTS,
                        ever_unknown: self.ever_unknown,
                        defects: WorkerDefects::default(),
                    };
                    let decision = after_attempt(context, outcome);
                    if matches!(outcome, AttemptOutcome::Unknown(_)) {
                        self.ever_unknown = true;
                    }
                    decision
                }
                Answer::Status(reading)
                    if self.identity == Identity::Keyed
                        && matches!(
                            self.state,
                            CashoutState::OutcomeUnknown | CashoutState::ProviderPending
                        ) =>
                {
                    if matches!(reading, StatusReading::NotFound) {
                        self.not_found_reads += 1;
                    } else {
                        self.not_found_reads = 0;
                    }
                    let context = StatusContext {
                        state: self.state,
                        attempts: self.attempts,
                        max_attempts: MAX_ATTEMPTS,
                        not_found_reads: self.not_found_reads,
                        required_not_found_reads: REQUIRED_NOT_FOUND,
                        defects: WorkerDefects::default(),
                    };
                    let decision = after_status(context, reading);
                    if let Decision::Resend { .. } = decision {
                        assert!(
                            self.not_found_reads >= REQUIRED_NOT_FOUND,
                            "a keyed resend needs spaced not-found reads"
                        );
                    }
                    if matches!(
                        decision,
                        Decision::Settle {
                            money: Money::Release,
                            ..
                        }
                    ) {
                        assert!(
                            matches!(reading, StatusReading::Failed | StatusReading::Reversed),
                            "only a provider's own failure releases after an unknown"
                        );
                    }
                    decision
                }
                // The answer does not apply in this state; the worker would not ask for it.
                Answer::Attempt(_) | Answer::Status(_) => return,
            };
            self.apply(decision, answer);
        }

        fn apply(&mut self, decision: Decision, answer: &Answer) {
            match decision {
                Decision::Settle { money, state } => {
                    assert_eq!(self.settled, None, "money settles at most once");
                    if money == Money::Release && self.ever_unknown {
                        assert!(
                            matches!(
                                answer,
                                Answer::Status(StatusReading::Failed | StatusReading::Reversed)
                            ),
                            "an unknown outcome is never released by a send's own reply"
                        );
                    }
                    self.settled = Some(money);
                    self.state = state;
                }
                Decision::Hold { state, .. } => self.state = state,
                Decision::Resend { rotate_reference } => {
                    if rotate_reference {
                        self.reference_rotations += 1;
                    }
                    self.not_found_reads = 0;
                    self.state = CashoutState::Queued;
                }
            }
        }
    }

    proptest! {
        #[test]
        fn unknown_outcomes_never_settle_and_unkeyed_never_resend(
            identity in identity(),
            attempts in 1..=MAX_ATTEMPTS,
            ever_unknown in any::<bool>(),
            end in end(),
        ) {
            let context = AttemptContext {
                identity,
                attempts,
                max_attempts: MAX_ATTEMPTS,
                ever_unknown,
                defects: WorkerDefects::default(),
            };
            let decision = after_attempt(context, &AttemptOutcome::Unknown(end));
            prop_assert!(!matches!(decision, Decision::Settle { .. }), "{:?}", decision);
            if identity == Identity::Unkeyed {
                prop_assert!(!matches!(decision, Decision::Resend { .. }), "{:?}", decision);
            }
            prop_assert_eq!(after_recovery(context), decision);
        }

        #[test]
        fn final_refusal_after_an_unknown_never_releases(
            identity in identity(),
            attempts in 1..=MAX_ATTEMPTS,
        ) {
            let context = AttemptContext {
                identity,
                attempts,
                max_attempts: MAX_ATTEMPTS,
                ever_unknown: true,
                defects: WorkerDefects::default(),
            };
            prop_assert_eq!(after_attempt(context, &AttemptOutcome::Refused(Refusal::Final)), REVIEW);
        }

        #[test]
        fn any_run_settles_once_within_its_attempts(
            identity in identity(),
            answers in proptest::collection::vec(answer(), 0..40),
        ) {
            let mut run = Run::new(identity);
            for answer in &answers {
                run.step(answer);
            }
            prop_assert!(run.attempts <= MAX_ATTEMPTS);
            prop_assert_eq!(run.sends_after_unknown_unkeyed, 0);
            prop_assert_eq!(run.reference_rotations, 0);
            if run.settled.is_some() {
                prop_assert!(matches!(
                    run.state,
                    CashoutState::Succeeded | CashoutState::Failed | CashoutState::Reversed
                ));
            }
        }
    }
}

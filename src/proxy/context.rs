//! The request context's contract (milestone 5a, slice 1, part 2b-iii-b):
//! which [`Section`]s a request carries, which [`Phase`] provides each, and
//! which [`Module`]s read them, checked once at startup ([`validate`]).
//!
//! The kernel's phases ([`super::kernel`]) hand the sections on as typed
//! values, each built by the one phase that owns it and lent read-only to
//! the phases after it: the identity (`Arc<Identity>`, from
//! authentication), the request facts (`AdmitFacts`, from read), the route
//! (`Routed`, from route), the admission (the `Admission` ticket, from
//! admit), and the usage and outcome (the `UsageRecord`, from observe and
//! complete). This module states that contract as data,
//! so a module that reads a section nobody provides before its slot runs
//! (a budget reading usage at admission, say) stops the gateway at startup
//! rather than reading nothing at request time. Milestone 5c's
//! configurable modules declare themselves the same way.

use std::fmt;

use crate::{
    error::ReasonCode,
    record::{DecisionRow, UsageRecorder},
};

/// The tracing target of decision records, so an operator can turn them on
/// alone (`RUST_LOG=garmr::decision=debug`).
pub const DECISION_TARGET: &str = "garmr::decision";

/// What a phase decided.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Read: the body's facts were read.
    Accepted,
    /// Route: a listed model, or the endpoint's own provider.
    Routed,
    /// Route: an unlisted model, sent to the forwarding provider.
    Forwarded,
    /// Route: an `[aliases]` name, sent to its target (5a slice 5).
    Aliased,
    /// Admit: the budget gate let the request through.
    Admitted,
    /// The phase ended the request before anything reached the provider.
    Refused,
    /// Send: the provider answered with a status passed on to the client.
    Answered,
    /// Send: the provider could not be reached, or answered with a status
    /// Garmr does not pass on.
    Failed,
    /// Send: an alias's target failed before the first byte (it could not
    /// be reached, or answered 401, 403, 429 or a 5xx), and the alias's
    /// next target was tried (5a slice 5, part 3c). Nothing of it reached
    /// the client.
    FellBack,
    /// Admit: a `policy` callout allowed the request (5c).
    Allowed,
    /// Admit: a `policy` callout failed and its entry says
    /// `on_failure = "skip"`, so the request went on (5c).
    Skipped,
}

impl Outcome {
    /// The outcome's name in the record.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::Routed => "routed",
            Self::Forwarded => "forwarded",
            Self::Aliased => "aliased",
            Self::Admitted => "admitted",
            Self::Refused => "refused",
            Self::Answered => "answered",
            Self::Failed => "failed",
            Self::FellBack => "fell_back",
            Self::Allowed => "allowed",
            Self::Skipped => "skipped",
        }
    }
}

/// One phase's decision record: the phase, what it decided and why, by
/// stable names only. It holds no prompt, response, key, model text or
/// URL: the provider by slug, the reason by its [`ReasonCode`], the
/// provider's answer by its status. Written as one debug event in the
/// request's span ([`Decision::write`]); slice 5's admin lookup reads them
/// by request ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Decision<'a> {
    /// The phase that decided.
    pub phase: Phase,
    /// What it decided.
    pub outcome: Outcome,
    /// The provider's slug, once the request has one.
    pub provider: Option<&'a str>,
    /// Why the request ended here, for `Refused` and `Failed`.
    pub reason: Option<ReasonCode>,
    /// The provider's status, for `Answered` and `Failed` after an answer.
    pub status: Option<u16>,
    /// The `[aliases]` name the client sent, on the route's record when
    /// the request named one (its outcome is then `aliased`): the
    /// operator's own configured name, never request text.
    pub alias: Option<&'a str>,
    /// The callout entry's configured `name`, on a callout's record (5c).
    pub callout: Option<&'a str>,
    /// The callout's own reason code (or `invalid_reason`), on a denial.
    pub callout_reason: Option<&'a str>,
}

impl<'a> Decision<'a> {
    /// A phase that let the request go on.
    #[must_use]
    pub const fn passed(phase: Phase, outcome: Outcome, provider: Option<&'a str>) -> Self {
        Self {
            phase,
            outcome,
            provider,
            reason: None,
            status: None,
            alias: None,
            callout: None,
            callout_reason: None,
        }
    }

    /// A phase that ended the request before it reached the provider.
    #[must_use]
    pub const fn refused(phase: Phase, provider: Option<&'a str>, reason: ReasonCode) -> Self {
        Self {
            phase,
            outcome: Outcome::Refused,
            provider,
            reason: Some(reason),
            status: None,
            alias: None,
            callout: None,
            callout_reason: None,
        }
    }

    /// The same record with the provider's status.
    #[must_use]
    pub const fn with_status(self, status: u16) -> Self {
        Self {
            status: Some(status),
            ..self
        }
    }

    /// The same record with why it ended.
    #[must_use]
    pub const fn because(self, reason: ReasonCode) -> Self {
        Self {
            reason: Some(reason),
            ..self
        }
    }

    /// The same record naming the `[aliases]` name the request used.
    #[must_use]
    pub const fn for_alias(self, alias: Option<&'a str>) -> Self {
        Self { alias, ..self }
    }

    /// The same record naming the callout entry that decided and, on a
    /// denial, its code: the operator's name and the callout's bounded
    /// code, never callout text.
    #[must_use]
    pub const fn for_callout(self, callout: &'a str, reason: Option<&'a str>) -> Self {
        Self {
            callout: Some(callout),
            callout_reason: reason,
            ..self
        }
    }

    /// Writes the record: one debug event, target [`DECISION_TARGET`], in
    /// the current span (the request's, which carries its ID), and the same
    /// record on the request's usage record, for the decision store.
    pub fn write(&self, recorder: &mut UsageRecorder) {
        self.log();
        recorder.decided(self.row());
    }

    /// The debug event alone, for a request whose recorder is gone (its
    /// admission task failed, and its record was written on drop).
    pub fn log(&self) {
        tracing::debug!(
            target: DECISION_TARGET,
            phase = self.phase.as_str(),
            outcome = self.outcome.as_str(),
            provider = self.provider,
            reason = self.reason.map(ReasonCode::as_str),
            upstream_status = self.status,
            alias = self.alias,
            callout = self.callout,
            callout_reason = self.callout_reason,
            "decision"
        );
    }

    /// The owned record the usage record carries.
    #[must_use]
    pub fn row(&self) -> DecisionRow {
        DecisionRow {
            phase: self.phase.as_str(),
            outcome: self.outcome.as_str(),
            provider: self.provider.map(str::to_owned),
            reason: self.reason,
            status: self.status,
            alias: self.alias.map(str::to_owned),
            callout: self.callout.map(str::to_owned),
            callout_reason: self.callout_reason.map(str::to_owned),
            at: time::UtcDateTime::now(),
        }
    }
}

/// The kernel's phases, in the order every request runs them (the PRD's
/// `authenticate → read → route → admit → send → observe stream → complete
/// → record`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Phase {
    /// The gateway key, in the route's middleware.
    Authenticate,
    /// The body and its facts.
    Read,
    /// The provider the request goes to.
    Route,
    /// The budget gate.
    Admit,
    /// The request to the provider.
    Send,
    /// The provider's answer, metered as it streams.
    Observe,
    /// The request's end: its status and what it settles at.
    Complete,
    /// The usage record, given to the sinks.
    Record,
}

impl Phase {
    /// Every phase, in order.
    pub const ALL: [Self; 8] = [
        Self::Authenticate,
        Self::Read,
        Self::Route,
        Self::Admit,
        Self::Send,
        Self::Observe,
        Self::Complete,
        Self::Record,
    ];

    /// The phase's name in logs and spans.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Authenticate => "authenticate",
            Self::Read => "read",
            Self::Route => "route",
            Self::Admit => "admit",
            Self::Send => "send",
            Self::Observe => "observe",
            Self::Complete => "complete",
            Self::Record => "record",
        }
    }
}

impl fmt::Display for Phase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A part of a request's context. Each has exactly one owner, the module
/// that writes it; every other module reads it, never writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Section {
    /// Who is asking: key, member, team and org.
    Identity,
    /// What the body says that admission needs: model label, caps, tools.
    /// Never prompt text.
    Facts,
    /// The provider chosen, and whether the model was forwarded unlisted.
    Route,
    /// The budget gate's ticket: the strategy, the estimate, the amount
    /// held and the prices it was taken at, which settlement uses.
    Admission,
    /// The tokens the provider reported, or that they are uncertain.
    Usage,
    /// The status, and what the request settles at.
    Outcome,
}

impl Section {
    /// Every section.
    pub const ALL: [Self; 6] = [
        Self::Identity,
        Self::Facts,
        Self::Route,
        Self::Admission,
        Self::Usage,
        Self::Outcome,
    ];

    /// The section's name in errors.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Identity => "identity",
            Self::Facts => "facts",
            Self::Route => "route",
            Self::Admission => "admission",
            Self::Usage => "usage",
            Self::Outcome => "outcome",
        }
    }
}

impl fmt::Display for Section {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One module's declaration: the phase it runs in, the section it owns
/// (if any) and the sections it reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Module {
    /// The module's name in errors.
    pub name: &'static str,
    /// The phase it runs in.
    pub slot: Phase,
    /// The section it writes, which no other module may.
    pub writes: Option<Section>,
    /// The sections it reads. Each must be written by a module in an
    /// earlier phase.
    pub reads: &'static [Section],
}

/// The modules every gateway runs today, in phase order, as the code reads
/// them: the record (and so the ledger and metrics) carries the model label
/// from the facts and settles the budget's ticket.
pub const BUILT_IN_MODULES: &[Module] = &[
    Module {
        name: "auth",
        slot: Phase::Authenticate,
        writes: Some(Section::Identity),
        reads: &[],
    },
    Module {
        name: "facts",
        slot: Phase::Read,
        writes: Some(Section::Facts),
        reads: &[],
    },
    Module {
        name: "router",
        slot: Phase::Route,
        writes: Some(Section::Route),
        reads: &[Section::Facts],
    },
    Module {
        name: "budget",
        slot: Phase::Admit,
        writes: Some(Section::Admission),
        reads: &[Section::Identity, Section::Facts, Section::Route],
    },
    Module {
        name: "meter",
        slot: Phase::Observe,
        writes: Some(Section::Usage),
        reads: &[Section::Route],
    },
    Module {
        name: "recorder",
        slot: Phase::Complete,
        writes: Some(Section::Outcome),
        reads: &[
            Section::Identity,
            Section::Facts,
            Section::Route,
            Section::Admission,
            Section::Usage,
        ],
    },
    Module {
        name: "ledger",
        slot: Phase::Record,
        writes: None,
        reads: &[
            Section::Identity,
            Section::Facts,
            Section::Route,
            Section::Admission,
            Section::Usage,
            Section::Outcome,
        ],
    },
    Module {
        name: "metrics",
        slot: Phase::Record,
        writes: None,
        reads: &[
            Section::Identity,
            Section::Facts,
            Section::Route,
            Section::Admission,
            Section::Usage,
            Section::Outcome,
        ],
    },
];

/// Why a set of modules can't run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ContextError {
    /// A module reads a section no module writes before its phase.
    #[error(
        "module `{module}` reads the {section} section in the {slot} phase, but no module \
         writes it before then"
    )]
    NotProvided {
        /// The reading module.
        module: &'static str,
        /// The section it reads.
        section: Section,
        /// The phase it runs in.
        slot: Phase,
    },
    /// Two modules write one section.
    #[error("modules `{first}` and `{second}` both write the {section} section")]
    OwnedTwice {
        /// The section.
        section: Section,
        /// The first module that writes it.
        first: &'static str,
        /// The second.
        second: &'static str,
    },
}

/// Checks that every section has at most one owner, and that every section
/// a module reads is written by a module in an earlier phase. The first
/// problem found, in the modules' order, is the error.
///
/// # Errors
///
/// [`ContextError::OwnedTwice`] or [`ContextError::NotProvided`].
pub fn validate(modules: &[Module]) -> Result<(), ContextError> {
    for (index, module) in modules.iter().enumerate() {
        let Some(section) = module.writes else {
            continue;
        };
        if let Some(first) = modules[..index]
            .iter()
            .find(|earlier| earlier.writes == Some(section))
        {
            return Err(ContextError::OwnedTwice {
                section,
                first: first.name,
                second: module.name,
            });
        }
    }
    for module in modules {
        for &section in module.reads {
            let provided = modules
                .iter()
                .any(|owner| owner.writes == Some(section) && owner.slot < module.slot);
            if !provided {
                return Err(ContextError::NotProvided {
                    module: module.name,
                    section,
                    slot: module.slot,
                });
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_callout_s_outcomes_are_allowed_refused_and_skipped() {
        assert_eq!(Outcome::Allowed.as_str(), "allowed");
        assert_eq!(Outcome::Skipped.as_str(), "skipped");
        assert_eq!(Outcome::Refused.as_str(), "refused");
    }

    #[test]
    fn only_a_skipped_callout_s_row_reads_as_a_skip_for_the_ledger_flag() {
        let skip =
            Decision::passed(Phase::Admit, Outcome::Skipped, None).for_callout("flaky", None);
        let allow =
            Decision::passed(Phase::Admit, Outcome::Allowed, None).for_callout("flaky", None);

        assert!(skip.row().is_callout_skip());
        assert!(!allow.row().is_callout_skip());
        assert!(
            !Decision::passed(Phase::Admit, Outcome::Skipped, None)
                .row()
                .is_callout_skip()
        );
    }

    #[test]
    fn a_callout_s_record_carries_the_entry_and_its_code_to_the_row() {
        // Arrange
        let decision = Decision::refused(Phase::Admit, Some("openai"), ReasonCode::CalloutDenied)
            .for_callout("office-hours", Some("outside_office_hours"));

        // Act
        let row = decision.row();

        // Assert
        assert_eq!(row.phase, "admit");
        assert_eq!(row.outcome, "refused");
        assert_eq!(row.callout.as_deref(), Some("office-hours"));
        assert_eq!(row.callout_reason.as_deref(), Some("outside_office_hours"));
        let plain = Decision::passed(Phase::Admit, Outcome::Admitted, None).row();
        assert!(plain.callout.is_none() && plain.callout_reason.is_none());
    }

    #[test]
    fn the_built_in_modules_form_a_valid_context() {
        // Arrange
        let modules = BUILT_IN_MODULES;

        // Act
        let checked = validate(modules);

        // Assert
        assert_eq!(checked, Ok(()));
    }

    #[test]
    fn every_section_has_exactly_one_built_in_owner() {
        // Arrange
        let owners = |section| {
            BUILT_IN_MODULES
                .iter()
                .filter(|module| module.writes == Some(section))
                .count()
        };

        // Act
        let counts: Vec<_> = Section::ALL.iter().map(|&s| (s, owners(s))).collect();

        // Assert
        assert!(
            counts.iter().all(|&(_, count)| count == 1),
            "one owner per section: {counts:?}"
        );
    }

    /// Pins the PRD's own example ("budgets read identity, route and usage"):
    /// at admission it reads identity, facts and route and writes the
    /// ticket that settlement, after usage, reads.
    #[test]
    fn the_budget_reads_identity_facts_and_route_at_admission_as_the_prd_says() {
        // Arrange
        let budget = BUILT_IN_MODULES
            .iter()
            .find(|module| module.name == "budget")
            .expect("the budget module");

        // Act
        let (slot, reads) = (budget.slot, budget.reads);

        // Assert
        assert_eq!(slot, Phase::Admit);
        assert_eq!(reads, [Section::Identity, Section::Facts, Section::Route]);
        assert_eq!(budget.writes, Some(Section::Admission));
    }

    #[test]
    fn a_module_reading_usage_at_admission_is_refused_at_startup() {
        // Arrange: usage is written while the answer streams, after admit.
        let mut modules = BUILT_IN_MODULES.to_vec();
        modules.push(Module {
            name: "too_early",
            slot: Phase::Admit,
            writes: None,
            reads: &[Section::Identity, Section::Usage],
        });

        // Act
        let checked = validate(&modules);

        // Assert
        assert_eq!(
            checked,
            Err(ContextError::NotProvided {
                module: "too_early",
                section: Section::Usage,
                slot: Phase::Admit,
            })
        );
    }

    #[test]
    fn a_module_reading_a_section_written_in_its_own_phase_is_refused() {
        // Arrange: the route is written in the route phase, so a second
        // module there can't count on it having run first.
        let mut modules = BUILT_IN_MODULES.to_vec();
        modules.push(Module {
            name: "same_phase",
            slot: Phase::Route,
            writes: None,
            reads: &[Section::Route],
        });

        // Act
        let checked = validate(&modules);

        // Assert
        assert!(matches!(
            checked,
            Err(ContextError::NotProvided {
                module: "same_phase",
                section: Section::Route,
                ..
            })
        ));
    }

    #[test]
    fn a_section_nobody_writes_is_refused() {
        // Arrange: no meter, so nothing writes usage.
        let modules: Vec<_> = BUILT_IN_MODULES
            .iter()
            .copied()
            .filter(|module| module.name != "meter")
            .collect();

        // Act
        let checked = validate(&modules);

        // Assert
        assert_eq!(
            checked,
            Err(ContextError::NotProvided {
                module: "recorder",
                section: Section::Usage,
                slot: Phase::Complete,
            })
        );
    }

    #[test]
    fn settling_with_no_budget_ahead_of_it_is_refused() {
        // Arrange: nothing admits, so there is no ticket to settle.
        let modules: Vec<_> = BUILT_IN_MODULES
            .iter()
            .copied()
            .filter(|module| module.name != "budget")
            .collect();

        // Act
        let checked = validate(&modules);

        // Assert
        assert_eq!(
            checked,
            Err(ContextError::NotProvided {
                module: "recorder",
                section: Section::Admission,
                slot: Phase::Complete,
            })
        );
    }

    #[test]
    fn a_second_owner_of_a_section_is_refused() {
        // Arrange
        let mut modules = BUILT_IN_MODULES.to_vec();
        modules.push(Module {
            name: "second_router",
            slot: Phase::Route,
            writes: Some(Section::Route),
            reads: &[],
        });

        // Act
        let checked = validate(&modules);

        // Assert
        assert_eq!(
            checked,
            Err(ContextError::OwnedTwice {
                section: Section::Route,
                first: "router",
                second: "second_router",
            })
        );
    }

    #[test]
    fn the_errors_name_the_module_section_and_phase_only() {
        // Arrange
        let error = ContextError::NotProvided {
            module: "too_early",
            section: Section::Usage,
            slot: Phase::Admit,
        };

        // Act
        let text = error.to_string();

        // Assert
        assert_eq!(
            text,
            "module `too_early` reads the usage section in the admit phase, but no module \
             writes it before then"
        );
    }

    #[test]
    fn phases_are_ordered_as_every_request_runs_them() {
        // Arrange
        let mut sorted = Phase::ALL;

        // Act
        sorted.sort();

        // Assert
        assert_eq!(sorted, Phase::ALL);
        assert_eq!(
            Phase::ALL.map(Phase::as_str),
            [
                "authenticate",
                "read",
                "route",
                "admit",
                "send",
                "observe",
                "complete",
                "record"
            ]
        );
    }
}

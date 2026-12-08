use batter_core::{DiagnosticCause, RedactedDiagnostic};

use crate::{
    AvailableExceedsCapacity, BatchError, CapacityError, CheckError, DeniedIndexOutOfRange,
    EmptyAllowedBatch, GcraPolicyError, IdentifierError, KeyHasherError, PolicyError,
    QuotaPeriodError, UsageExceedsCapacity,
    attempts::{AttemptCompletionError, AttemptPolicyError},
    gcra::ArithmeticOverflow,
};

impl RedactedDiagnostic for CapacityError {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        match self {
            Self::Zero => DiagnosticCause::new(
                "runlimit.capacity_zero",
                "capacity must be greater than zero",
            ),
            Self::TooLarge { .. } => DiagnosticCause::new(
                "runlimit.capacity_too_large",
                "capacity exceeds the portable maximum",
            ),
        }
    }
}

impl RedactedDiagnostic for QuotaPeriodError {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        match self {
            Self::Zero => {
                DiagnosticCause::new("runlimit.period_zero", "period must be greater than zero")
            }
            Self::NotWholeMilliseconds => DiagnosticCause::new(
                "runlimit.period_not_whole_milliseconds",
                "period must be an exact whole number of milliseconds",
            ),
            Self::TooLarge { .. } => DiagnosticCause::new(
                "runlimit.period_too_large",
                "period exceeds the portable maximum",
            ),
        }
    }
}

impl RedactedDiagnostic for PolicyError {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        match self {
            Self::ZeroLimit => DiagnosticCause::new(
                "runlimit.fixed_window_zero_limit",
                "fixed-window limit must be greater than zero",
            ),
            Self::LimitTooLarge { .. } => DiagnosticCause::new(
                "runlimit.fixed_window_limit_too_large",
                "fixed-window limit exceeds the portable maximum",
            ),
            Self::ZeroWindow => DiagnosticCause::new(
                "runlimit.fixed_window_zero_window",
                "fixed-window duration must be greater than zero",
            ),
            Self::WindowNotWholeMilliseconds => DiagnosticCause::new(
                "runlimit.fixed_window_not_whole_milliseconds",
                "fixed-window duration must be an exact whole number of milliseconds",
            ),
            Self::WindowTooLarge { .. } => DiagnosticCause::new(
                "runlimit.fixed_window_too_large",
                "fixed-window duration exceeds the portable maximum",
            ),
        }
    }
}

impl RedactedDiagnostic for GcraPolicyError {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        match self {
            Self::ZeroQuota => DiagnosticCause::new(
                "runlimit.gcra_zero_quota",
                "GCRA quota must be greater than zero",
            ),
            Self::QuotaTooLarge { .. } => DiagnosticCause::new(
                "runlimit.gcra_quota_too_large",
                "GCRA quota exceeds the portable maximum",
            ),
            Self::ZeroBurstCapacity => DiagnosticCause::new(
                "runlimit.gcra_zero_burst_capacity",
                "GCRA burst capacity must be greater than zero",
            ),
            Self::BurstCapacityTooLarge { .. } => DiagnosticCause::new(
                "runlimit.gcra_burst_capacity_too_large",
                "GCRA burst capacity exceeds the portable maximum",
            ),
            Self::ZeroPeriod => DiagnosticCause::new(
                "runlimit.gcra_zero_period",
                "GCRA period must be greater than zero",
            ),
            Self::PeriodNotWholeMilliseconds => DiagnosticCause::new(
                "runlimit.gcra_period_not_whole_milliseconds",
                "GCRA period must be an exact whole number of milliseconds",
            ),
            Self::PeriodTooLarge { .. } => DiagnosticCause::new(
                "runlimit.gcra_period_too_large",
                "GCRA period exceeds the portable maximum",
            ),
            Self::RefillDurationTooLarge { .. } => DiagnosticCause::new(
                "runlimit.gcra_refill_duration_too_large",
                "GCRA full-refill duration exceeds the portable maximum",
            ),
        }
    }
}

impl RedactedDiagnostic for CheckError {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        match self {
            Self::ZeroCost => DiagnosticCause::new(
                "runlimit.check_zero_cost",
                "check cost must be greater than zero",
            ),
            Self::CostExceedsCapacity { .. } => DiagnosticCause::new(
                "runlimit.check_cost_exceeds_capacity",
                "check cost exceeds the policy capacity",
            ),
        }
    }
}

impl RedactedDiagnostic for IdentifierError {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        match self {
            Self::Empty => {
                DiagnosticCause::new("runlimit.identifier_empty", "identifier must not be empty")
            }
            Self::TooLong { .. } => DiagnosticCause::new(
                "runlimit.identifier_too_long",
                "identifier exceeds the maximum length",
            ),
            Self::InvalidCharacter { .. } => DiagnosticCause::new(
                "runlimit.identifier_invalid_character",
                "identifier contains an unsupported character",
            ),
        }
    }
}

impl RedactedDiagnostic for BatchError {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        match self {
            Self::EmptyBatch => DiagnosticCause::new(
                "runlimit.batch_empty",
                "batch must contain at least one check",
            ),
            Self::DuplicateKey { .. } => DiagnosticCause::new(
                "runlimit.batch_duplicate_key",
                "batch repeats a logical counter",
            ),
            Self::BatchTooLarge { .. } => DiagnosticCause::new(
                "runlimit.batch_too_large",
                "batch exceeds the configured maximum check count",
            ),
            Self::MixedQuotaModes { .. } => DiagnosticCause::new(
                "runlimit.batch_mixed_quota_modes",
                "batch policies use different quota modes",
            ),
        }
    }
}

impl RedactedDiagnostic for KeyHasherError {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        match self {
            Self::SecretTooShort { .. } => DiagnosticCause::new(
                "runlimit.key_hasher_secret_too_short",
                "key-hashing secret is shorter than the security minimum",
            ),
        }
    }
}

impl RedactedDiagnostic for AttemptPolicyError {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        match self {
            Self::MaximumBelowInitial => DiagnosticCause::new(
                "runlimit.attempt_maximum_below_initial",
                "maximum delay must be at least the initial delay",
            ),
            Self::QuietBelowMaximum => DiagnosticCause::new(
                "runlimit.attempt_quiet_below_maximum",
                "quiet period must be at least the maximum delay",
            ),
        }
    }
}

impl RedactedDiagnostic for AttemptCompletionError {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        DiagnosticCause::new(
            "runlimit.attempt_completion_inconsistent",
            "completion metadata contradicted its application outcome",
        )
    }
}

impl RedactedDiagnostic for AvailableExceedsCapacity {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        DiagnosticCause::new(
            "runlimit.allowance_available_exceeds_capacity",
            "available quota exceeds the decision capacity",
        )
    }
}

impl RedactedDiagnostic for UsageExceedsCapacity {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        DiagnosticCause::new(
            "runlimit.allowance_usage_exceeds_capacity",
            "stored usage exceeds the policy capacity",
        )
    }
}

impl RedactedDiagnostic for DeniedIndexOutOfRange {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        DiagnosticCause::new(
            "runlimit.batch_denied_index_out_of_range",
            "denied batch index is outside the batch",
        )
    }
}

impl RedactedDiagnostic for EmptyAllowedBatch {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        DiagnosticCause::new(
            "runlimit.batch_allowed_empty",
            "allowed batch carries no allowances",
        )
    }
}

impl RedactedDiagnostic for ArithmeticOverflow {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        DiagnosticCause::new(
            "runlimit.gcra_arithmetic_overflow",
            "GCRA arithmetic exceeded the supported exact range",
        )
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::HashSet, time::Duration};

    use batter_core::RedactedDiagnostic;

    use crate::{
        AvailableExceedsCapacity, BatchError, Capacity, CapacityError, CheckError,
        DeniedIndexOutOfRange, EmptyAllowedBatch, GcraPolicyError, IdentifierError, KeyHasherError,
        PolicyError, QuotaMode, QuotaPeriodError, UsageExceedsCapacity,
        attempts::{AttemptCompletionError, AttemptPolicyError},
        gcra::ArithmeticOverflow,
    };

    #[test]
    fn every_variant_has_a_distinct_namespaced_code() {
        let second = Duration::from_secs(1);
        let capacity = Capacity::new(1).expect("one is a valid capacity");
        let errors: Vec<Box<dyn RedactedDiagnostic>> = vec![
            Box::new(CapacityError::Zero),
            Box::new(CapacityError::TooLarge {
                actual: 2,
                maximum: 1,
            }),
            Box::new(QuotaPeriodError::Zero),
            Box::new(QuotaPeriodError::NotWholeMilliseconds),
            Box::new(QuotaPeriodError::TooLarge {
                actual: second,
                maximum: second,
            }),
            Box::new(PolicyError::ZeroLimit),
            Box::new(PolicyError::LimitTooLarge {
                actual: 2,
                maximum: 1,
            }),
            Box::new(PolicyError::ZeroWindow),
            Box::new(PolicyError::WindowNotWholeMilliseconds),
            Box::new(PolicyError::WindowTooLarge {
                actual: second,
                maximum: second,
            }),
            Box::new(GcraPolicyError::ZeroQuota),
            Box::new(GcraPolicyError::QuotaTooLarge {
                actual: 2,
                maximum: 1,
            }),
            Box::new(GcraPolicyError::ZeroBurstCapacity),
            Box::new(GcraPolicyError::BurstCapacityTooLarge {
                actual: 2,
                maximum: 1,
            }),
            Box::new(GcraPolicyError::ZeroPeriod),
            Box::new(GcraPolicyError::PeriodNotWholeMilliseconds),
            Box::new(GcraPolicyError::PeriodTooLarge {
                actual: second,
                maximum: second,
            }),
            Box::new(GcraPolicyError::RefillDurationTooLarge {
                actual_millis: 2,
                maximum_millis: 1,
            }),
            Box::new(CheckError::ZeroCost),
            Box::new(CheckError::CostExceedsCapacity { cost: 2, capacity }),
            Box::new(IdentifierError::Empty),
            Box::new(IdentifierError::TooLong {
                actual: 2,
                maximum: 1,
            }),
            Box::new(IdentifierError::InvalidCharacter {
                index: 0,
                character: ' ',
            }),
            Box::new(BatchError::EmptyBatch),
            Box::new(BatchError::DuplicateKey {
                first_index: 0,
                duplicate_index: 1,
            }),
            Box::new(BatchError::BatchTooLarge {
                actual: 2,
                maximum: 1,
            }),
            Box::new(BatchError::MixedQuotaModes {
                first: QuotaMode::Enforce,
                index: 1,
                actual: QuotaMode::Shadow,
            }),
            Box::new(KeyHasherError::SecretTooShort {
                actual: 1,
                minimum: 32,
            }),
            Box::new(AttemptPolicyError::MaximumBelowInitial),
            Box::new(AttemptPolicyError::QuietBelowMaximum),
            Box::new(AttemptCompletionError),
            Box::new(AvailableExceedsCapacity {
                capacity,
                available: 2,
            }),
            Box::new(UsageExceedsCapacity { capacity, used: 2 }),
            Box::new(DeniedIndexOutOfRange {
                index: 1,
                batch_size: 1,
            }),
            Box::new(EmptyAllowedBatch),
            Box::new(ArithmeticOverflow),
        ];
        let mut codes = HashSet::new();
        for error in &errors {
            let code = error.diagnostic_cause().code;
            assert!(
                code.starts_with("runlimit."),
                "{code} uses the runlimit namespace"
            );
            assert!(codes.insert(code), "{code} is unique");
        }
    }
}

use serde::{Deserialize, Serialize};

macro_rules! db_enum {
    ($name:ident { $($variant:ident => $value:literal),+ $(,)? }) => {
        #[derive(Clone, Copy, Debug, serde::Deserialize, Eq, PartialEq, serde::Serialize)]
        pub enum $name {
            $(
                #[serde(rename = $value)]
                $variant,
            )+
        }

        impl $name {
            #[must_use]
            pub fn from_db_value(value: &str) -> Option<Self> {
                match value {
                    $($value => Some(Self::$variant),)+
                    _ => None,
                }
            }

            #[must_use]
            pub const fn as_db_value(self) -> &'static str {
                match self {
                    $(Self::$variant => $value,)+
                }
            }
        }

        impl std::str::FromStr for $name {
            type Err = ();

            fn from_str(value: &str) -> Result<Self, Self::Err> {
                Self::from_db_value(value).ok_or(())
            }
        }
    };
}

pub(super) use db_enum;

db_enum! {
    JobStage {
        Queued => "queued",
        Scheduled => "scheduled",
        Running => "running",
        Completed => "completed",
    }
}

db_enum! {
    JobStatus {
        Pending => "PENDING",
        Leased => "LEASED",
        Succeeded => "SUCCEEDED",
        DeadLettered => "DEAD_LETTERED",
        Canceled => "CANCELED",
    }
}

db_enum! {
    JobEventType {
        Enqueued => "ENQUEUED",
        Leased => "LEASED",
        Heartbeat => "HEARTBEAT",
        StageChanged => "STAGE_CHANGED",
        Progress => "PROGRESS",
        RetryScheduled => "RETRY_SCHEDULED",
        Succeeded => "SUCCEEDED",
        Failed => "FAILED",
        DeadLettered => "DEAD_LETTERED",
        Canceled => "CANCELED",
        Requeued => "REQUEUED",
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum JobFailureKind {
    Retryable,
    Terminal,
    Timeout,
    LeaseExpired,
    Panicked,
}

impl JobFailureKind {
    #[must_use]
    pub const fn is_retryable(self) -> bool {
        match self {
            Self::Retryable | Self::Timeout | Self::LeaseExpired => true,
            Self::Terminal | Self::Panicked => false,
        }
    }

    #[must_use]
    pub const fn as_db_value(self) -> &'static str {
        match self {
            Self::Retryable => "RETRYABLE",
            Self::Terminal => "TERMINAL",
            Self::Timeout => "TIMEOUT",
            Self::LeaseExpired => "LEASE_EXPIRED",
            Self::Panicked => "PANICKED",
        }
    }
}

db_enum! {
    WorkflowRunStatus {
        Running => "RUNNING",
        WaitingForExternal => "WAITING_FOR_EXTERNAL",
        Succeeded => "SUCCEEDED",
        CompletedWithErrors => "COMPLETED_WITH_ERRORS",
        Canceled => "CANCELED",
    }
}

impl WorkflowRunStatus {
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Succeeded | Self::CompletedWithErrors | Self::Canceled
        )
    }
}

db_enum! {
    WorkflowStepStatus {
        Blocked => "BLOCKED",
        WaitingForExternal => "WAITING_FOR_EXTERNAL",
        Enqueued => "ENQUEUED",
        Running => "RUNNING",
        Succeeded => "SUCCEEDED",
        Failed => "FAILED",
        Canceled => "CANCELED",
    }
}

impl WorkflowStepStatus {
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed | Self::Canceled)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        JobEventType, JobFailureKind, JobStage, JobStatus, WorkflowRunStatus, WorkflowStepStatus,
    };
    use crate::jobs::{WorkflowDependencyReleaseMode, WorkflowStepExecutionKind};

    macro_rules! check_values {
        ($name:ident, $($variant:ident => $expected:literal),+ $(,)?) => {
            for (value, text) in [$(($name::$variant, $expected)),+] {
                assert_eq!(value.as_db_value(), text);
                assert_eq!($name::from_db_value(text), Some(value));
                assert_eq!(text.parse::<$name>(), Ok(value));
                assert_eq!(serde_json::to_value(value).expect("serialize"), text);
                assert_eq!(serde_json::from_value::<$name>(text.into()).expect("deserialize"), value);
            }
            assert_eq!($name::from_db_value("unknown"), None);
            assert_eq!("unknown".parse::<$name>(), Err(()));
            assert!(serde_json::from_value::<$name>("unknown".into()).is_err());
        };
    }

    #[test]
    fn job_failure_kind_retry_eligibility_is_exhaustive() {
        for (kind, expected) in [
            (JobFailureKind::Retryable, true),
            (JobFailureKind::Terminal, false),
            (JobFailureKind::Timeout, true),
            (JobFailureKind::LeaseExpired, true),
            (JobFailureKind::Panicked, false),
        ] {
            assert_eq!(
                kind.is_retryable(),
                expected,
                "unexpected policy for {kind:?}"
            );
        }
    }

    #[test]
    fn job_stage_roundtrips_db_and_json_values() {
        check_values!(JobStage,
            Queued => "queued",
            Scheduled => "scheduled",
            Running => "running",
            Completed => "completed",
        );
    }

    #[test]
    fn job_status_roundtrips_db_and_json_values() {
        check_values!(JobStatus,
            Pending => "PENDING",
            Leased => "LEASED",
            Succeeded => "SUCCEEDED",
            DeadLettered => "DEAD_LETTERED",
            Canceled => "CANCELED",
        );
    }

    #[test]
    fn job_event_type_roundtrips_db_and_json_values() {
        check_values!(JobEventType,
            Enqueued => "ENQUEUED",
            Leased => "LEASED",
            Heartbeat => "HEARTBEAT",
            StageChanged => "STAGE_CHANGED",
            Progress => "PROGRESS",
            RetryScheduled => "RETRY_SCHEDULED",
            Succeeded => "SUCCEEDED",
            Failed => "FAILED",
            DeadLettered => "DEAD_LETTERED",
            Canceled => "CANCELED",
            Requeued => "REQUEUED",
        );
    }

    #[test]
    fn workflow_run_status_roundtrips_db_and_json_values() {
        check_values!(WorkflowRunStatus,
            Running => "RUNNING",
            WaitingForExternal => "WAITING_FOR_EXTERNAL",
            Succeeded => "SUCCEEDED",
            CompletedWithErrors => "COMPLETED_WITH_ERRORS",
            Canceled => "CANCELED",
        );
    }

    #[test]
    fn workflow_step_status_roundtrips_db_and_json_values() {
        check_values!(WorkflowStepStatus,
            Blocked => "BLOCKED",
            WaitingForExternal => "WAITING_FOR_EXTERNAL",
            Enqueued => "ENQUEUED",
            Running => "RUNNING",
            Succeeded => "SUCCEEDED",
            Failed => "FAILED",
            Canceled => "CANCELED",
        );
    }

    #[test]
    fn workflow_step_execution_kind_roundtrips_db_and_json_values() {
        check_values!(WorkflowStepExecutionKind,
            Job => "JOB",
            External => "EXTERNAL",
        );
    }

    #[test]
    fn workflow_dependency_release_mode_roundtrips_db_and_json_values() {
        check_values!(WorkflowDependencyReleaseMode,
            OnTerminal => "ON_TERMINAL",
            OnSuccess => "ON_SUCCESS",
        );
    }
}

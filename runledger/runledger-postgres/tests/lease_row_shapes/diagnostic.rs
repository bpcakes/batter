//! The public error classification, independent of its rendered message.
use runledger_postgres::{Error, JobLeaseDecodeError, QueryErrorCategory, QueryErrorKind};

#[derive(Clone, Debug)]
pub struct QueryDiagnostic {
    category: QueryErrorCategory,
    kind: Option<QueryErrorKind>,
    pub code: &'static str,
    pub decode: Option<JobLeaseDecodeError>,
    sqlstate: Option<String>,
    constraint: Option<String>,
}

impl QueryDiagnostic {
    pub fn domain(&self, category: QueryErrorCategory, kind: Option<QueryErrorKind>) -> bool {
        self.category == category
            && self.kind == kind
            && self.sqlstate.is_none()
            && self.constraint.is_none()
    }

    pub fn fixed(&self, category: QueryErrorCategory, kind: QueryErrorKind) -> bool {
        self.domain(category, Some(kind)) && self.decode.is_none()
    }

    pub fn rejected_zero_attempt_event(&self) -> bool {
        self.category == QueryErrorCategory::Validation
            && self.kind.is_none()
            && self.decode.is_none()
            && self.code == "db.business_rule_violation"
            && self.sqlstate.as_deref() == Some("23514")
            && self.constraint.as_deref() == Some("chk_job_events_attempt_nonnegative")
    }
}

#[derive(Clone, Debug)]
pub enum ObservedError {
    Query(QueryDiagnostic),
    CommitUnconfirmed(Option<String>),
    Other(&'static str),
}

impl ObservedError {
    pub fn batch_error_key(&self) -> String {
        match self {
            Self::Query(q) => {
                let category = format!("{:?}", q.category).to_ascii_lowercase();
                let fields = serde_json::json!([
                    category,
                    q.code,
                    q.sqlstate,
                    q.constraint,
                    q.kind.map(|kind| format!("{kind:?}")),
                    q.decode.map(|cause| format!("{cause:?}"))
                ]);
                format!("batch_query{fields}")
            }
            Self::CommitUnconfirmed(state) => {
                format!("batch_commit_unconfirmed{}", serde_json::json!([state]))
            }
            Self::Other(name) => format!("batch_{name}"),
        }
    }
}

impl std::fmt::Display for ObservedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Query(query) => write!(f, "{query:?}"),
            Self::CommitUnconfirmed(state) => write!(f, "CommitUnconfirmed({state:?})"),
            Self::Other(name) => f.write_str(name),
        }
    }
}

pub fn error_detail(error: &Error) -> ObservedError {
    match error {
        Error::QueryError(q) => ObservedError::Query(QueryDiagnostic {
            category: q.category(),
            kind: q.kind(),
            code: q.code(),
            decode: q.lease_decode_error(),
            sqlstate: q.sqlstate().map(str::to_owned),
            constraint: q.constraint().map(str::to_owned),
        }),
        Error::CommitUnconfirmed(commit) => ObservedError::CommitUnconfirmed(commit.sqlstate()),
        Error::RollbackFailure(_) => ObservedError::Other("RollbackFailure"),
        Error::ConnectionError(_) => ObservedError::Other("ConnectionError"),
        Error::ConfigError(_) => ObservedError::Other("ConfigError"),
        Error::MigrationError(_) => ObservedError::Other("MigrationError"),
    }
}

#[test]
fn batch_keys_retain_exact_diagnostic_values() {
    let key = |code, state: Option<&str>, constraint: Option<&str>| {
        ObservedError::Query(QueryDiagnostic {
            code,
            category: QueryErrorCategory::Conflict,
            kind: None,
            decode: None,
            sqlstate: state.map(str::to_owned),
            constraint: constraint.map(str::to_owned),
        })
        .batch_error_key()
    };
    let actual = key("db.unique_violation", Some("23505"), Some("uq_attempt"));
    assert_ne!(
        actual,
        key("DB.UNIQUE_VIOLATION", Some("23505"), Some("uq_attempt"))
    );
    assert_ne!(
        actual,
        key("db.unique_violation", Some("23505"), Some("UQ_ATTEMPT"))
    );
    assert_ne!(
        key("db.query_failed", None, None),
        key("db.query_failed", None, Some("no_constraint"))
    );
}

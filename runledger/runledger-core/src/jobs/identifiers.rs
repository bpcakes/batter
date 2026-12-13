use std::fmt;

use super::identifier_macros::define_identifier;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdentifierValidationError {
    BlankJobType,
    BlankWorkflowType,
    BlankStepKey,
}

impl fmt::Display for IdentifierValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BlankJobType => write!(f, "job_type must be non-empty"),
            Self::BlankWorkflowType => write!(f, "workflow_type must be non-empty"),
            Self::BlankStepKey => write!(f, "step_key must be non-empty"),
        }
    }
}

impl std::error::Error for IdentifierValidationError {}

fn validate_identifier(
    value: &str,
    blank_error: IdentifierValidationError,
) -> Result<(), IdentifierValidationError> {
    if value.trim().is_empty() {
        Err(blank_error)
    } else {
        Ok(())
    }
}

define_identifier!(JobType, JobTypeName, BlankJobType);
define_identifier!(WorkflowType, WorkflowTypeName, BlankWorkflowType);
define_identifier!(StepKey, StepKeyName, BlankStepKey);

#[cfg(feature = "sqlx-postgres")]
mod sqlx_postgres {
    use super::{
        IdentifierValidationError, JobType, JobTypeName, StepKey, StepKeyName, WorkflowType,
        WorkflowTypeName,
    };
    use sqlx::decode::Decode;
    use sqlx::encode::{Encode, IsNull};
    use sqlx::error::BoxDynError;
    use sqlx::postgres::{PgArgumentBuffer, PgTypeInfo, PgValueRef};
    use sqlx::{Postgres, Type};

    macro_rules! impl_text_codec {
        ($identifier:ident $(<$lifetime:lifetime>)?, $text:ty) => {
            impl $(<$lifetime>)? Type<Postgres> for $identifier $(<$lifetime>)? {
                fn type_info() -> PgTypeInfo {
                    <$text as Type<Postgres>>::type_info()
                }

                fn compatible(ty: &PgTypeInfo) -> bool {
                    <$text as Type<Postgres>>::compatible(ty)
                }
            }

            impl<'q> Encode<'q, Postgres> for $identifier $(<$lifetime>)? {
                fn encode_by_ref(&self, buf: &mut PgArgumentBuffer) -> Result<IsNull, BoxDynError> {
                    <&str as Encode<Postgres>>::encode(self.as_str(), buf)
                }

                fn size_hint(&self) -> usize {
                    self.as_str().len()
                }
            }
        };
    }

    macro_rules! impl_postgres_identifier {
        ($borrowed:ident, $owned_identifier:ident) => {
            impl_text_codec!($borrowed<'q>, &str);
            impl_text_codec!($owned_identifier, String);

            impl<'r> Decode<'r, Postgres> for $owned_identifier {
                fn decode(value: PgValueRef<'r>) -> Result<Self, BoxDynError> {
                    let value = <String as Decode<Postgres>>::decode(value)?;
                    Self::try_from(value).map_err(|error: IdentifierValidationError| error.into())
                }
            }
        };
    }

    impl_postgres_identifier!(JobType, JobTypeName);
    impl_postgres_identifier!(WorkflowType, WorkflowTypeName);
    impl_postgres_identifier!(StepKey, StepKeyName);
}

#[cfg(test)]
mod tests {
    macro_rules! identifier_tests {
        ($module:ident, $borrowed:ident, $owned:ident, $error:ident, $sample:literal, $message:literal) => {
            mod $module {
                use std::collections::HashMap;

                use super::super::{IdentifierValidationError, $borrowed, $owned};

                #[test]
                fn compares_with_text_and_supports_borrowed_lookup() {
                    let text = $sample.to_owned();
                    let borrowed = $borrowed::new($sample);
                    let owned = $owned::new($sample).expect("valid identifier");
                    assert_eq!(borrowed, $sample);
                    assert_eq!($sample, borrowed);
                    assert_eq!(borrowed, text);
                    assert_eq!(text, borrowed);
                    assert_eq!(owned, $sample);
                    assert_eq!($sample, owned);
                    assert_eq!(owned, text);
                    assert_eq!(text, owned);
                    assert_eq!(owned, borrowed);
                    assert_eq!(borrowed, owned);
                    assert_eq!(owned.as_borrowed(), borrowed);
                    assert_eq!(HashMap::from([(borrowed, 42)]).get($sample), Some(&42));
                    assert_eq!(HashMap::from([(owned, 42)]).get($sample), Some(&42));
                }

                #[test]
                fn blank_text_stays_unchecked_only_in_borrowed_new() {
                    let error = IdentifierValidationError::$error;
                    for text in ["", " ", "   ", "\t\n"] {
                        let borrowed = $borrowed::new(text);
                        assert_eq!(borrowed.as_str(), text);
                        assert_eq!($borrowed::try_new(text), Err(error));
                        assert_eq!($borrowed::try_from(text), Err(error));
                        assert_eq!($owned::new(text), Err(error));
                        assert_eq!($owned::try_from(text.to_owned()), Err(error));
                        assert_eq!($owned::try_from(borrowed), Err(error));
                        assert_eq!(text.parse::<$owned>(), Err(error));
                        let json = serde_json::to_string(text).expect("serialize text");
                        let err =
                            serde_json::from_str::<$owned>(&json).expect_err("blank identifier");
                        assert_eq!(err.to_string(), $message);
                    }
                }

                #[test]
                fn converts_borrowed_text_and_roundtrips_through_serde() {
                    let value = $owned::new($sample).expect("valid identifier");
                    let borrowed = $borrowed::new($sample);
                    assert_eq!($owned::try_from(borrowed).as_ref(), Ok(&value));
                    let json = serde_json::to_string(&value).expect("serialize identifier");
                    assert_eq!(
                        serde_json::from_str::<$owned>(&json).expect("deserialize identifier"),
                        value
                    );
                    assert_eq!(
                        serde_json::from_str::<$borrowed<'_>>(&json).expect("borrow text"),
                        borrowed
                    );
                }
            }
        };
    }

    identifier_tests!(
        job_type,
        JobType,
        JobTypeName,
        BlankJobType,
        "jobs.test",
        "job_type must be non-empty"
    );
    identifier_tests!(
        workflow_type,
        WorkflowType,
        WorkflowTypeName,
        BlankWorkflowType,
        "workflow.test",
        "workflow_type must be non-empty"
    );
    identifier_tests!(
        step_key,
        StepKey,
        StepKeyName,
        BlankStepKey,
        "step.test",
        "step_key must be non-empty"
    );
}

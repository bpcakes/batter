use std::{borrow::Cow, error::Error as StdError};

use sqlx::error::DatabaseError;

pub(crate) fn source_sqlstate(error: &(dyn StdError + 'static)) -> Option<String> {
    let mut current = error.source();
    while let Some(source) = current {
        if let Some(sqlx_error) = source.downcast_ref::<sqlx::Error>() {
            return sqlx_error
                .as_database_error()
                .and_then(DatabaseError::code)
                .map(Cow::into_owned);
        }
        current = source.source();
    }
    None
}

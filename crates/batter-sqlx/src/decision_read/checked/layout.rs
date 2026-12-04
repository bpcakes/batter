//! Validate one runtime row description against the macro's struct fields.
use super::column_name::field_name;
use sqlx::{
    Column, Decode, Postgres, Row, Type,
    postgres::{PgColumn, PgRow, PgTypeInfo},
};
use std::collections::HashMap;

/// Name and type check inferred from one checked output struct field.
pub struct Field {
    name: &'static str,
    check: fn(&PgTypeInfo) -> Result<(), sqlx::error::BoxDynError>,
}

impl Field {
    /// Infer the Rust field type from an uncalled projection. A raw pointer
    /// also permits fields of packed records, which can be unaligned.
    pub const fn new<O, T: Type<Postgres>>(name: &'static str, _: fn(&O) -> *const T) -> Self {
        Self {
            name,
            check: |ty| {
                if T::compatible(ty) {
                    Ok(())
                } else {
                    Err(sqlx::error::mismatched_types::<Postgres, T>(ty))
                }
            },
        }
    }
}

pub(super) fn resolve(fields: &[Field], columns: &[PgColumn]) -> Result<Vec<usize>, sqlx::Error> {
    if fields.len() != columns.len() {
        return Err(sqlx::Error::ColumnDecode {
            index: "0".into(),
            source: format!(
                "expected exactly {} columns for checked decision query, got {}",
                fields.len(),
                columns.len()
            )
            .into(),
        });
    }
    let mut by_name = HashMap::with_capacity(columns.len());
    for column in columns {
        if let Some(name) = field_name(column.name())
            && by_name.insert(name, column).is_some()
        {
            return Err(sqlx::Error::ColumnDecode {
                index: name.into(),
                source: "ambiguous output column name".into(),
            });
        }
    }
    fields
        .iter()
        .map(|field| {
            let name = field.name.strip_prefix("r#").unwrap_or(field.name);
            let column = by_name
                .get(name)
                .ok_or_else(|| sqlx::Error::ColumnNotFound(name.into()))?;
            (field.check)(column.type_info()).map_err(|source| sqlx::Error::ColumnDecode {
                index: name.into(),
                source,
            })?;
            Ok(column.ordinal())
        })
        .collect()
}

/// Fields of a single row in the macro's declared struct-field order.
pub struct RowFields<'r> {
    row: &'r PgRow,
    ordinals: std::slice::Iter<'r, usize>,
}

impl<'r> RowFields<'r> {
    pub(super) fn new(row: &'r PgRow, ordinals: &'r [usize]) -> Self {
        Self {
            row,
            ordinals: ordinals.iter(),
        }
    }

    /// Decode the next field, whose ordinal and SQL type were validated together.
    pub fn decode<T: Decode<'r, Postgres>>(&mut self) -> Result<T, sqlx::Error> {
        let ordinal = self.ordinals.next().ok_or_else(|| {
            sqlx::Error::Protocol("checked row decoder exhausted its field layout".into())
        })?;
        self.row.try_get_unchecked(*ordinal)
    }
}

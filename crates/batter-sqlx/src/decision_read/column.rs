use sqlx::{Column, Decode, Postgres, Row, Type, postgres::PgRow};

/// Decode a field whose output name must occur exactly once in the PostgreSQL row.
///
/// Give decision fields distinct aliases when joining tables. This lookup checks
/// the actual projection before using SQLx's type-checked ordinal read. A missing
/// name yields [`sqlx::Error::ColumnNotFound`] and a duplicate yields
/// [`sqlx::Error::ColumnDecode`], even if both columns have the requested type.
///
/// ```no_run
/// # async fn example(read: batter_sqlx::PgDecisionRead<'_>) -> Result<bool, batter_sqlx::PgDecisionError> {
/// let query = sqlx::query("SELECT p.approved AS policy_approved, r.approved AS request_approved \
///                          FROM policies p JOIN requests r ON r.policy_id = p.id WHERE r.id = $1")
///     .bind(42_i64)
///     .try_map(|row| batter_sqlx::try_get_unique::<bool>(&row, "request_approved"));
/// read.fetch_one(query).await
/// # }
/// ```
pub fn try_get_unique<'r, T>(row: &'r PgRow, name: &str) -> Result<T, sqlx::Error>
where
    T: Decode<'r, Postgres> + Type<Postgres>,
{
    let mut matching = row.columns().iter().filter(|column| column.name() == name);
    let column = matching
        .next()
        .ok_or_else(|| sqlx::Error::ColumnNotFound(name.into()))?;
    if matching.next().is_some() {
        return Err(sqlx::Error::ColumnDecode {
            index: name.into(),
            source: "ambiguous output column name".into(),
        });
    }
    row.try_get(column.ordinal())
}

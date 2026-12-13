use sqlx::types::Uuid;

macro_rules! impl_visibility {
    ($scope:ty) => {
        impl $scope {
            pub(in crate::jobs) const fn from_legacy(organization_id: Option<Uuid>) -> Self {
                match organization_id {
                    Some(organization_id) => Self::Organization(organization_id),
                    None => Self::Admin,
                }
            }

            pub(in crate::jobs) const fn visibility_predicate(self) -> (bool, Option<Uuid>) {
                match self {
                    Self::Global => (false, None),
                    Self::Organization(organization_id) => (false, Some(organization_id)),
                    Self::Admin => (true, None),
                }
            }
        }
    };
}

impl_visibility!(super::JobReadScope);
impl_visibility!(super::WorkflowRunReadScope);
impl_visibility!(super::JobCancellationScope);

// SQLx requires literal SQL for compile-time checking. Keep the projection and
// filters at each call site, but select the scope predicate here. Separate
// statements keep organization predicates indexable even with generic prepared
// plans; a nullable equality or an admin OR flag cannot guarantee that.
//
// $1 is reserved for organization identity in every branch. Global/Admin bind
// NULL and test that parameter so the remaining filter positions stay stable.
macro_rules! scoped_list {
    ($row:path, $pool:expr, $scope:expr, $prefix:literal, $suffix:expr, $($arg:expr),+ $(,)?) => {
        match $scope {
            $crate::jobs::JobReadScope::Organization(id) => {
                sqlx::query_as!(
                    $row, $prefix + " organization_id = $1 " + $suffix,
                    Some(id), $($arg),+
                ).fetch_all($pool).await
            }
            $crate::jobs::JobReadScope::Global => {
                sqlx::query_as!(
                    $row, $prefix + " ($1::uuid IS NULL AND organization_id IS NULL) " + $suffix,
                    None::<sqlx::types::Uuid>, $($arg),+
                ).fetch_all($pool).await
            }
            $crate::jobs::JobReadScope::Admin => {
                sqlx::query_as!(
                    $row, $prefix + " $1::uuid IS NULL " + $suffix,
                    None::<sqlx::types::Uuid>, $($arg),+
                ).fetch_all($pool).await
            }
        }
    };
}

pub(super) use scoped_list;

macro_rules! scoped_lookup {
    ($row:path, $pool:expr, $scope:expr, $prefix:literal, $suffix:expr, $($arg:expr),+ $(,)?) => {
        match $scope {
            $crate::jobs::JobScope::Organization(id) => {
                sqlx::query_as!(
                    $row, $prefix + " organization_id = $1 " + $suffix,
                    Some(id), $($arg),+
                ).fetch_optional($pool).await
            }
            $crate::jobs::JobScope::Global => {
                sqlx::query_as!(
                    $row, $prefix + " ($1::uuid IS NULL AND organization_id IS NULL) " + $suffix,
                    None::<sqlx::types::Uuid>, $($arg),+
                ).fetch_optional($pool).await
            }
        }
    };
}

pub(super) use scoped_lookup;

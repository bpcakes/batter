use crate::{ErrorClass, ExplicitValue, StoreError, request::RequestedValue};
use batter_flags_core::{
    Kind,
    low_level::{DecodedState, decode_state},
};
use sqlx::{Row, postgres::PgRow};

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum Shape {
    ReleaseToggle,
    ReleaseEnum,
    ModeToggle,
    ModeEnum,
    Switch,
}
impl Shape {
    pub(crate) fn read(row: &PgRow) -> Result<Self, StoreError> {
        Self::from_tags(
            row.try_get::<&str, _>("kind")?,
            row.try_get::<&str, _>("value_type")?,
        )
    }
    pub(crate) fn from_tags(kind: &str, value_type: &str) -> Result<Self, StoreError> {
        match (kind, value_type) {
            ("release", "toggle") => Ok(Self::ReleaseToggle),
            ("release", "enum") => Ok(Self::ReleaseEnum),
            ("mode", "toggle") => Ok(Self::ModeToggle),
            ("mode", "enum") => Ok(Self::ModeEnum),
            ("switch", "switch") => Ok(Self::Switch),
            _ => Err(StoreError::classified(ErrorClass::InvalidData)),
        }
    }
    pub(crate) fn tags(self) -> (&'static str, &'static str) {
        match self {
            Self::ReleaseToggle => ("release", "toggle"),
            Self::ReleaseEnum => ("release", "enum"),
            Self::ModeToggle => ("mode", "toggle"),
            Self::ModeEnum => ("mode", "enum"),
            Self::Switch => ("switch", "switch"),
        }
    }
    pub(crate) fn accepts(self, request: &RequestedValue) -> bool {
        match request {
            RequestedValue::DeclaredFlag(_) => match self {
                Self::ReleaseToggle | Self::ReleaseEnum | Self::ModeToggle | Self::ModeEnum => true,
                Self::Switch => false,
            },
            RequestedValue::DeclaredSwitch(_) => self == Self::Switch,
            RequestedValue::Explicit(v) => self == Self::explicit(v),
        }
    }
    pub(crate) fn closed_vocabulary_admits(self, request: &RequestedValue) -> bool {
        use batter_flags_core::{FlagValue, Toggle};
        match (self, request) {
            (Self::ReleaseToggle | Self::ModeToggle, RequestedValue::DeclaredFlag(variant)) => {
                Toggle::from_variant(&variant.0).is_some()
            }
            (
                Self::ReleaseEnum | Self::ModeEnum | Self::Switch,
                RequestedValue::DeclaredFlag(_),
            )
            | (_, RequestedValue::DeclaredSwitch(_) | RequestedValue::Explicit(_)) => true,
        }
    }
    pub(crate) fn explicit(value: &ExplicitValue) -> Self {
        match value {
            ExplicitValue::ReleaseToggle(_) => Self::ReleaseToggle,
            ExplicitValue::ReleaseEnum(_) => Self::ReleaseEnum,
            ExplicitValue::ModeToggle(_) => Self::ModeToggle,
            ExplicitValue::ModeEnum(_) => Self::ModeEnum,
            ExplicitValue::Switch(_) => Self::Switch,
        }
    }
    pub(crate) fn decode(self, text: &str) -> Option<DecodedState<'_>> {
        let kind = match self {
            Self::ReleaseToggle | Self::ReleaseEnum => Kind::Release,
            Self::ModeToggle | Self::ModeEnum => Kind::Mode,
            Self::Switch => Kind::Switch,
        };
        decode_state(kind, text)
    }
}
pub(crate) struct ExistingRow {
    pub(crate) shape: Shape,
    pub(crate) state: serde_json::Value,
    pub(crate) version: i64,
}
pub(crate) enum StoredRow {
    Absent,
    Active(ExistingRow),
    Archived(ExistingRow),
}
impl StoredRow {
    pub(crate) fn read(
        row: Option<PgRow>,
    ) -> Result<std::ops::ControlFlow<crate::Refusal, Self>, StoreError> {
        use std::ops::ControlFlow::{Break, Continue};
        let Some(row) = row else {
            return Ok(Continue(Self::Absent));
        };
        let shape = Shape::read(&row)?;
        let state = match shape.decode(row.try_get("state")?) {
            Some(DecodedState::Flag(variant)) => {
                serde_json::json!({"encoding":1,"variant":variant})
            }
            Some(DecodedState::Switch(state)) => {
                serde_json::json!({"encoding":1,"switch":state.as_str()})
            }
            None => return Ok(Break(crate::Refusal::UnknownRowEncoding)),
        };
        let existing = ExistingRow {
            shape,
            state,
            version: row.try_get("updated_version")?,
        };
        Ok(Continue(
            match row.try_get::<Option<i64>, _>("archived_version")? {
                None => Self::Active(existing),
                Some(_) => Self::Archived(existing),
            },
        ))
    }
    pub(crate) fn existing(&self) -> Option<&ExistingRow> {
        match self {
            Self::Absent => None,
            Self::Active(row) | Self::Archived(row) => Some(row),
        }
    }
    pub(crate) fn version(&self) -> i64 {
        match self {
            // The compare-and-set protocol reserves version zero for an absent row.
            Self::Absent => 0,
            Self::Active(row) | Self::Archived(row) => row.version,
        }
    }
}

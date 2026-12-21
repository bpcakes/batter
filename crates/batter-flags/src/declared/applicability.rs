use batter_flags_core::{Declared, EnvironmentClass, Owners, ProcessKind};

#[derive(Clone, Copy)]
pub(crate) struct Process<'a> {
    pub(crate) kind: &'a ProcessKind,
    pub(crate) class: &'a EnvironmentClass,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Applicability {
    Presentable,
    OutsideClass(EnvironmentClass),
    Pinner(ClassFit),
    NotOwned,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum ClassFit {
    Inside,
    Outside,
}

impl Applicability {
    pub(crate) fn of(declared: &Declared<'_>, process: Process<'_>) -> Self {
        let owned = match declared.owners() {
            Owners::All => true,
            Owners::Only(kinds) => kinds.contains(process.kind),
        };
        let outside = declared.only_in().filter(|only| *only != process.class);
        match (owned, outside) {
            (true, Some(only)) => Self::OutsideClass(only.clone()),
            (true, None) => Self::Presentable,
            (false, _) if !declared.pinned_by().contains(process.kind) => Self::NotOwned,
            (false, Some(_)) => Self::Pinner(ClassFit::Outside),
            (false, None) => Self::Pinner(ClassFit::Inside),
        }
    }

    pub(crate) fn may_present(&self) -> bool {
        matches!(self, Self::Presentable)
    }

    pub(crate) fn evaluates(&self) -> bool {
        matches!(self, Self::Presentable | Self::OutsideClass(_))
    }

    pub(crate) fn replays_pins(&self) -> bool {
        !matches!(self, Self::NotOwned)
    }

    pub(crate) fn outside_class(&self) -> bool {
        matches!(
            self,
            Self::OutsideClass(_) | Self::Pinner(ClassFit::Outside)
        )
    }
}

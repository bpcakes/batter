use batter_flags_core::{FlagKey, SwitchState, Version};
use batter_flags_postgres::{Archive, Request, Variant, Write, WriteOutcome, WritePolicy};

use crate::commands::{Command, Guard, KillState, ListFilter};

pub(crate) enum Plan {
    List(ListFilter),
    Show(FlagKey),
    History(FlagKey, HistoryWindow),
    Fleet(FleetQuery),
    Write {
        name: &'static str,
        key: FlagKey,
        request: Request,
        policy: WritePolicy,
        after: AfterWrite,
    },
}

pub(crate) enum FleetQuery {
    All,
    Declaring(FlagKey),
    Rollout(batter_flags_postgres::WriteId),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum HistoryWindow {
    Newest,
    After(Version),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AfterWrite {
    Nothing,
    FloorWarning,
}

impl AfterWrite {
    pub(crate) fn for_outcome(self, outcome: &WriteOutcome) -> Self {
        match outcome {
            // A process floor can keep a switch engaged even if the store already says released.
            WriteOutcome::Written { .. }
            | WriteOutcome::WrittenUndeclared { .. }
            | WriteOutcome::Unchanged { .. } => self,
            WriteOutcome::RevisionMismatch { .. }
            | WriteOutcome::Refused(_)
            | WriteOutcome::Uncertain { .. } => Self::Nothing,
        }
    }
}

impl Plan {
    pub(crate) fn name(&self) -> &'static str {
        match self {
            Self::List(_) => "list",
            Self::Show(_) => "show",
            Self::History(..) => "history",
            Self::Fleet(_) => "fleet",
            Self::Write { name, .. } => name,
        }
    }
}

pub(crate) fn plan(command: Command) -> Result<Plan, String> {
    let name = command.name();
    let key =
        |text: &str| FlagKey::new(text).map_err(|_| "the key is not a valid flag key".to_owned());
    let write = |key: FlagKey, request: Request, guard: &Guard, after| Plan::Write {
        name,
        key,
        request,
        policy: guard.policy(),
        after,
    };
    Ok(match command {
        Command::List { filter } => Plan::List(filter),
        Command::Show { key: text } => Plan::Show(key(&text)?),
        Command::History { key: text, after } => Plan::History(
            key(&text)?,
            after.map_or(HistoryWindow::Newest, |after| {
                HistoryWindow::After(Version::new(after))
            }),
        ),
        Command::Fleet { write, flag } => Plan::Fleet(match (write, flag) {
            (None, None) => FleetQuery::All,
            (None, Some(text)) => FleetQuery::Declaring(key(&text)?),
            (Some(write), None) => FleetQuery::Rollout(write),
            (Some(_), Some(_)) => return Err("--write and --flag are mutually exclusive".into()),
        }),
        Command::Set {
            key: text,
            variant,
            guard,
        } => {
            let flag = key(&text)?;
            let variant =
                Variant::new(&variant).map_err(|_| "the variant is not valid".to_owned())?;
            write(
                flag.clone(),
                Request::Write(Write::set(flag, variant, guard.change()?)),
                &guard,
                AfterWrite::Nothing,
            )
        }
        Command::Kill {
            switch,
            state,
            guard,
        } => {
            let flag = key(&switch)?;
            let (target, after) = match state {
                KillState::Engage => (SwitchState::Engaged, AfterWrite::Nothing),
                KillState::Release => (SwitchState::Released, AfterWrite::FloorWarning),
            };
            write(
                flag.clone(),
                Request::Write(Write::kill(flag, target, guard.change()?)),
                &guard,
                after,
            )
        }
        Command::Archive { key: text, guard } => {
            let flag = key(&text)?;
            write(
                flag.clone(),
                Request::Archive(Archive::new(flag, guard.change()?)),
                &guard,
                AfterWrite::Nothing,
            )
        }
        Command::Restore { key: text, guard } => {
            let flag = key(&text)?;
            write(
                flag.clone(),
                Request::Restore(Archive::new(flag, guard.change()?)),
                &guard,
                AfterWrite::Nothing,
            )
        }
    })
}

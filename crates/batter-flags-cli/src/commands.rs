use batter_flags_core::FlagKey;
use batter_flags_postgres::{
    Actor, Change, ChangeReason, Continuation, Coordination, Declaration, Earlier, Expiry,
    FlipPolicy, HistoryEntry, InvariantPolicy, KeyListing, PooledStore, Precondition, ProcessState,
    Reference, RevisionGuard, SnapshotReport, StoreError, Stored, WriteInterrupt, WritePolicy,
};
use serde_json::{Value, json};
use tokio::time::Instant;

use crate::{
    exit::Exit,
    output::Report,
    plan::{AfterWrite, HistoryWindow, Plan},
};

#[derive(Debug, clap::Subcommand)]
pub(crate) enum Command {
    #[command(about = "Lists every stored or declared key")]
    List {
        #[command(flatten)]
        filter: ListFilter,
    },
    #[command(about = "Shows one key and the `revision_guard` accepted by `--if-revision`")]
    Show { key: String },
    #[command(about = "Sets a release or mode flag to a variant")]
    Set {
        key: String,
        variant: String,
        #[command(flatten)]
        guard: Guard,
    },
    #[command(
        about = "Engages or releases a kill switch",
        mut_arg("accept_invariant_hold", |arg| arg.help(
            "Has no effect on kill. A switch change can cause new holds without this option"
        ))
    )]
    Kill {
        switch: String,
        state: KillState,
        #[command(flatten)]
        guard: Guard,
    },
    #[command(
        about = "Archives a key no Live or Silent process declares",
        mut_arg("accept_rolling_flip", |arg| arg.help(
            "Has no effect on archive. Archiving skips the coordinated flip check"
        )),
        mut_arg("accept_invariant_hold", |arg| arg.help(
            "Has no effect on archive. Archiving skips invariant checks"
        ))
    )]
    Archive {
        key: String,
        #[command(flatten)]
        guard: Guard,
    },
    #[command(
        about = "Restores an archived key",
        mut_arg("accept_invariant_hold", |arg| arg.help(
            "For flags, allow new holds, a continuing hold on the restored flag or unjudged catalogs. Restored switches can cause holds without this option"
        ))
    )]
    Restore {
        key: String,
        #[command(flatten)]
        guard: Guard,
    },
    #[command(about = "Shows a key's newest audited events, or one page after a version")]
    History {
        key: String,
        #[arg(
            long,
            help = "Read the page of events after this version instead of the newest page; `0` starts from the first event"
        )]
        after: Option<u64>,
    },
    #[command(about = "Shows the fleet or checks publication progress for a write")]
    Fleet {
        #[arg(
            long,
            conflicts_with = "flag",
            help = "Check the VERSION/UUID from a write report or audit history. Later confirmed versions count even if the process skipped this version"
        )]
        write: Option<batter_flags_postgres::WriteId>,
        #[arg(long)]
        flag: Option<String>,
    },
}

#[derive(Debug, clap::Args)]
#[group(id = "filter", multiple = false)]
pub(crate) struct ListFilter {
    #[arg(
        long,
        help = "Only declared release flags past their expiry on the server's date"
    )]
    expired: bool,
    #[arg(
        long,
        help = "Only keys whose declaring catalogs no process row references"
    )]
    orphaned: bool,
    #[arg(long, help = "Only declared keys with no stored row")]
    declared_only: bool,
}

#[derive(Clone, Copy, Debug, clap::ValueEnum)]
pub(crate) enum KillState {
    Engage,
    Release,
}

#[derive(Debug, clap::Args)]
pub(crate) struct Guard {
    #[arg(long)]
    actor: String,
    #[arg(long)]
    reason: String,
    #[arg(
        long,
        value_name = "GUARD",
        help = "Use the revision_guard from show: 0 for an absent key or VERSION/UUID"
    )]
    if_revision: Option<String>,
    #[arg(long, help = "Write whatever the key's revision is")]
    yes: bool,
    #[arg(
        long,
        help = "Accept a poll-by-poll rollout of a flip the catalog marks coordinated"
    )]
    accept_rolling_flip: bool,
    #[arg(
        long,
        help = "Allow new cross-flag holds, a continuing hold on this flag or unjudged catalogs. A held flag serves its declared base"
    )]
    accept_invariant_hold: bool,
}

impl Command {
    pub(crate) fn name(&self) -> &'static str {
        match self {
            Self::List { .. } => "list",
            Self::Show { .. } => "show",
            Self::Set { .. } => "set",
            Self::Kill { .. } => "kill",
            Self::Archive { .. } => "archive",
            Self::Restore { .. } => "restore",
            Self::History { .. } => "history",
            Self::Fleet { .. } => "fleet",
        }
    }
}

pub(crate) async fn run(
    plan: Plan,
    store: &PooledStore,
    deadline: Instant,
    interrupt: &mut WriteInterrupt,
) -> Report {
    let name = plan.name();
    let preflight = async { Ok(store.preflight(deadline).await?) };
    let outcome = match interruptible(interrupt, preflight).await {
        Ok(()) => execute(plan, store, deadline, interrupt).await,
        Err(failure) => Err(failure),
    };
    match outcome {
        Ok(report) => report,
        Err(Failure::Store(error)) => crate::writes::failed(name, &error),
        Err(Failure::Interrupted) => interrupted(name),
    }
}

pub(crate) fn interrupted(name: &'static str) -> Report {
    Report::new(
        name,
        Exit::Failed,
        "interrupted",
        "interrupted before any write; nothing written",
    )
}

pub(crate) enum Failure {
    Store(StoreError),
    Interrupted,
}

async fn interruptible<T>(
    interrupt: &mut WriteInterrupt,
    work: impl Future<Output = Result<T, Failure>>,
) -> Result<T, Failure> {
    tokio::select! {
        biased;
        () = interrupt.wait() => Err(Failure::Interrupted),
        outcome = work => outcome,
    }
}

impl From<StoreError> for Failure {
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}

async fn execute(
    plan: Plan,
    store: &PooledStore,
    deadline: Instant,
    interrupt: &mut WriteInterrupt,
) -> Result<Report, Failure> {
    match plan {
        Plan::List(filter) => interruptible(interrupt, list(store, deadline, &filter)).await,
        Plan::Show(key) => {
            interruptible(interrupt, async {
                let listing = store.key(&key, deadline).await?;
                Ok(Report::new(
                    "show",
                    Exit::Ok,
                    "ok",
                    format!("revision guard {}", listing.revision),
                )
                .with_data(listed(&listing)))
            })
            .await
        }
        Plan::History(key, window) => {
            interruptible(interrupt, history(store, deadline, &key, window)).await
        }
        Plan::Fleet(query) => {
            let fleet = crate::fleet::report::<Failure>(store, deadline, query);
            interruptible(interrupt, fleet).await
        }
        Plan::Write {
            name,
            key,
            request,
            policy,
            after,
        } => {
            let outcome = store
                .submit_with_interrupt(request, policy, deadline, interrupt)
                .await?;
            let follow_up = after.for_outcome(&outcome);
            let report = crate::writes::outcome_report(name, &key, outcome);
            Ok(match follow_up {
                AfterWrite::FloorWarning => {
                    crate::fleet::floor_warning(store, deadline, &key, report, interrupt).await
                }
                AfterWrite::Nothing => report,
            })
        }
    }
}

async fn list(
    store: &PooledStore,
    deadline: Instant,
    filter: &ListFilter,
) -> Result<Report, Failure> {
    let keys: Vec<Value> = store
        .keys(deadline)
        .await?
        .iter()
        .filter(|listing| filter.admits(listing))
        .map(listed)
        .collect();
    Ok(
        Report::new("list", Exit::Ok, "ok", format!("{} keys", keys.len()))
            .with_data(Value::Array(keys)),
    )
}

async fn history(
    store: &PooledStore,
    deadline: Instant,
    key: &FlagKey,
    window: HistoryWindow,
) -> Result<Report, Failure> {
    let (events, more) = match window {
        HistoryWindow::Newest => {
            let recent = store.recent_history(key, deadline).await?;
            let more = match recent.earlier {
                Earlier::None => None,
                Earlier::Retained => Some(
                    "older events are retained; read them from the start with --after 0".to_owned(),
                ),
            };
            (recent.entries, more)
        }
        HistoryWindow::After(after) => {
            let page = store.history(Some(key), after, deadline).await?;
            let more = match page.next {
                Continuation::Complete => None,
                Continuation::After(last) => Some(format!(
                    "more events follow; re-run with --after {}",
                    last.get()
                )),
            };
            (page.entries, more)
        }
    };
    let entries: Vec<Value> = events.iter().map(event).collect();
    let report = Report::new(
        "history",
        Exit::Ok,
        "ok",
        format!("{} entries", entries.len()),
    )
    .with_data(Value::Array(entries));
    Ok(match more {
        Some(warning) => report.warn(warning),
        None => report,
    })
}

fn event(entry: &HistoryEntry) -> Value {
    json!({
        "version": entry.write_id.version().get(), "write_id": entry.write_id.to_string(),
        "operation": entry.operation,
        "actor": entry.actor,
        "reason": entry.reason,
        "guard": entry.guard,
        "recorded_by": entry.recorded_by,
        "recorded_at": entry.recorded_at.to_rfc3339(),
        "after": entry.after.value(),
    })
}

impl Guard {
    pub(crate) fn policy(&self) -> WritePolicy {
        WritePolicy {
            flip: if self.accept_rolling_flip {
                FlipPolicy::AcceptRolling
            } else {
                FlipPolicy::RefuseCoordinated
            },
            invariants: if self.accept_invariant_hold {
                InvariantPolicy::AcceptHeld
            } else {
                InvariantPolicy::RefuseUnmet
            },
        }
    }

    pub(crate) fn change(&self) -> Result<Change, String> {
        let actor = Actor::new(&self.actor)
            .map_err(|_| "--actor must be 1 to 128 bytes without control characters".to_owned())?;
        let reason = ChangeReason::new(&self.reason).map_err(|_| {
            "--reason must be 1 to 1024 bytes without control characters".to_owned()
        })?;
        let precondition = match (self.if_revision.as_deref(), self.yes) {
            (Some(text), false) => {
                let guard = text.parse::<RevisionGuard>().map_err(|_| {
                    "--if-revision requires 0 or VERSION/UUID from the revision_guard field of show".to_owned()
                })?;
                Precondition::UnchangedSince(guard)
            }
            (None, true) => Precondition::Unconditional,
            _ => {
                return Err("pass exactly one of --if-revision GUARD or --yes".to_owned());
            }
        };
        Ok(Change::new(actor, reason, precondition))
    }
}

impl ListFilter {
    fn admits(&self, listing: &KeyListing) -> bool {
        match (
            &listing.declaration,
            self.expired,
            self.orphaned,
            self.declared_only,
        ) {
            (_, false, false, false) => true,
            (
                Declaration::Retained {
                    expiry: Expiry::Passed(_),
                    ..
                },
                true,
                _,
                _,
            ) => true,
            (
                Declaration::Retained {
                    reference: Reference::Orphaned,
                    ..
                },
                _,
                true,
                _,
            ) => true,
            (Declaration::Retained { .. }, _, _, true) => listing.stored == Stored::Absent,
            _ => false,
        }
    }
}

fn listed(listing: &KeyListing) -> Value {
    let (state, stored) = match &listing.stored {
        Stored::Absent => (Value::Null, "absent"),
        Stored::Active(state) => (state.value().clone(), "active"),
        Stored::Archived(state) => (state.value().clone(), "archived"),
    };
    let declaration = match &listing.declaration {
        Declaration::Undeclared => json!({"declared": false}),
        Declaration::Retained {
            coordinated,
            expiry,
            reference,
        } => json!({
            "declared": true,
            "coordinated": *coordinated == Coordination::Coordinated,
            "expiry": match expiry { Expiry::None => Value::Null, Expiry::On(d) | Expiry::Passed(d) => json!(d) },
            "expired": matches!(expiry, Expiry::Passed(_)),
            "orphaned": *reference == Reference::Orphaned,
        }),
    };
    json!({
        "key": listing.key,
        "kind": listing.kind,
        "value_type": listing.value_type,
        "revision": listing.revision.version().get(),
        "revision_guard": listing.revision.to_string(),
        "stored": stored,
        "state": state,
        "declaration": declaration,
    })
}

pub(crate) fn snapshot_text(report: SnapshotReport) -> (&'static str, Option<u64>) {
    match report {
        SnapshotReport::NotLoaded => ("not_loaded", None),
        SnapshotReport::PersistedFile(version) => ("persisted_file", Some(version.get())),
        SnapshotReport::ControlPlane(version) => ("control_plane", Some(version.get())),
    }
}

pub(crate) fn state_text(state: ProcessState) -> &'static str {
    match state {
        ProcessState::Live => "live",
        ProcessState::Silent => "silent",
        ProcessState::Stopped => "stopped",
    }
}

use std::{fmt, sync::Arc};

use runlimit_core::{BatchDecision, Check, Decision, Observer};

use crate::{
    Clock, MemoryStoreConfig, MemoryStoreStats, PoisonedShardError, SystemClock,
    shards::{
        BatchAlgorithm, BatchSessionError, BoundedShards, CheckSessionError, QuotaAlgorithm,
        execute_batch, execute_check,
    },
};

pub(crate) trait StoreAlgorithm: BatchAlgorithm {
    type CheckError;
    type CheckAllError;

    fn check_error(error: CheckSessionError<Self::EvalError>) -> Self::CheckError;
    fn check_all_error(error: BatchSessionError<Self::EvalError>) -> Self::CheckAllError;
}

pub(crate) struct ShellBuilder<C> {
    config: MemoryStoreConfig,
    clock: C,
}

impl ShellBuilder<SystemClock> {
    pub(crate) fn new(config: MemoryStoreConfig) -> Self {
        Self {
            config,
            clock: SystemClock::new(),
        }
    }
}

impl<C> ShellBuilder<C> {
    pub(crate) fn with_clock<D: Clock>(self, clock: D) -> ShellBuilder<D> {
        ShellBuilder {
            config: self.config,
            clock,
        }
    }
}

impl<C: Clock> ShellBuilder<C> {
    pub(crate) fn build<A: QuotaAlgorithm>(self) -> StoreShell<A, C> {
        StoreShell {
            clock: self.clock,
            shards: BoundedShards::new(self.config),
            observer: None,
        }
    }
}

pub(crate) struct StoreShell<A: QuotaAlgorithm, C> {
    clock: C,
    shards: BoundedShards<A::Entry>,
    observer: Option<Arc<dyn Observer>>,
}

impl<A: QuotaAlgorithm, C> StoreShell<A, C> {
    pub(crate) fn set_observer(&mut self, observer: Arc<dyn Observer>) {
        self.observer = Some(observer);
    }

    pub(crate) fn fmt_debug(&self, name: &str, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct(name)
            .field("config", self.shards.config())
            .field("has_observer", &self.observer.is_some())
            .field("poisoned_shards", &self.shards.poisoned_count())
            .field("shard_state", &Redacted)
            .finish_non_exhaustive()
    }

    pub(crate) fn stats(&self) -> Result<MemoryStoreStats, PoisonedShardError> {
        self.shards.stats()
    }

    pub(crate) fn clear(&self) -> Result<(), PoisonedShardError> {
        self.shards.clear()
    }

    pub(crate) fn recover_poisoned(&self) -> usize {
        self.shards.recover_poisoned()
    }

    #[cfg(test)]
    pub(crate) const fn shards(&self) -> &BoundedShards<A::Entry> {
        &self.shards
    }
}

impl<A: StoreAlgorithm, C: Clock> StoreShell<A, C> {
    pub(crate) fn check(&self, check: &Check<'_, A::Policy>) -> Result<Decision, A::CheckError> {
        execute_check::<A, C>(&self.shards, &self.clock, self.observer.as_deref(), check)
            .map_err(A::check_error)
    }

    pub(crate) fn check_all(
        &self,
        checks: &[Check<'_, A::Policy>],
    ) -> Result<BatchDecision, A::CheckAllError> {
        execute_batch::<A, C>(&self.shards, &self.clock, self.observer.as_deref(), checks)
            .map_err(A::check_all_error)
    }
}

struct Redacted;

impl fmt::Debug for Redacted {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("[REDACTED]")
    }
}

macro_rules! impl_store {
    ($store:ident, $builder:ident, $policy:ty, $check_error:ty, $batch_error:ty) => {
        impl<C> std::fmt::Debug for $store<C> {
            fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                self.shell.fmt_debug(stringify!($store), formatter)
            }
        }

        impl $store<SystemClock> {
            /// Creates a store using the system monotonic clock.
            pub fn new(config: MemoryStoreConfig) -> Self {
                Self::builder(config).build()
            }

            /// Starts an empty store. Choose its clock before building it.
            pub fn builder(config: MemoryStoreConfig) -> $builder<SystemClock> {
                $builder {
                    shell: ShellBuilder::new(config),
                }
            }
        }

        impl<C> $builder<C> {
            /// Selects the monotonic clock for the lifetime of the store.
            pub fn with_clock<D: Clock>(self, clock: D) -> $builder<D> {
                $builder {
                    shell: self.shell.with_clock(clock),
                }
            }
        }

        impl<C: Clock> $builder<C> {
            /// Builds an empty store whose timestamps use the selected clock.
            pub fn build(self) -> $store<C> {
                $store {
                    shell: self.shell.build(),
                }
            }
        }

        impl<C> $store<C> {
            /// Installs an observer that runs after shard locks are released.
            /// Callback panics cannot change the admission result.
            #[must_use]
            pub fn with_observer(
                mut self,
                observer: std::sync::Arc<dyn runlimit_core::Observer>,
            ) -> Self {
                self.shell.set_observer(observer);
                self
            }
        }

        impl<C: Clock> $store<C> {
            /// Returns current storage usage.
            ///
            /// # Errors
            /// Returns an error if a shard is poisoned.
            pub fn stats(&self) -> Result<MemoryStoreStats, PoisonedShardError> {
                self.shell.stats()
            }

            /// Removes every stored counter.
            ///
            /// # Errors
            /// Returns an error if a shard is poisoned.
            pub fn clear(&self) -> Result<(), PoisonedShardError> {
                self.shell.clear()
            }

            /// Reopens all poisoned shards atomically and returns their count.
            /// Discarding their counters can admit previously denied requests.
            /// Healthy shards keep their counters. Safe to call through an `Arc`.
            pub fn recover_poisoned(&self) -> usize {
                self.shell.recover_poisoned()
            }
        }

        impl<C: Clock> runlimit_core::Limiter for $store<C> {
            type Policy = $policy;
            type CheckError = $check_error;
            type CheckAllError = $batch_error;

            #[expect(
                clippy::unused_async_trait_impl,
                reason = "Limiter requires deferring the synchronous check until first poll"
            )]
            async fn check(
                &self,
                check: &Check<'_, Self::Policy>,
            ) -> Result<Decision, Self::CheckError> {
                $store::check(self, check)
            }

            #[expect(
                clippy::unused_async_trait_impl,
                reason = "Limiter requires deferring the synchronous batch until first poll"
            )]
            async fn check_all(
                &self,
                checks: &[Check<'_, Self::Policy>],
            ) -> Result<BatchDecision, Self::CheckAllError> {
                $store::check_all(self, checks)
            }
        }
    };
}

pub(crate) use impl_store;

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use runlimit_core::Check;

    use crate::{GcraStore, MemoryStore, MemoryStoreConfig, test_support};

    #[test]
    fn both_stores_print_one_redacted_shape() {
        let config = MemoryStoreConfig::new(8).unwrap();
        let fixed_window = MemoryStore::new(config.clone());
        let gcra = GcraStore::new(config);
        let subject = test_support::subject(0xab);
        let fixed_window_policy =
            test_support::fixed_window("shell.debug", "client", 2, Duration::from_mins(1));
        let gcra_policy = test_support::gcra("shell.debug", 2, Duration::from_mins(1), 2);
        assert!(
            fixed_window
                .check(&Check::new(subject.bind(&fixed_window_policy)))
                .unwrap()
                .permits_request()
        );
        assert!(
            gcra.check(&Check::new(subject.bind(&gcra_policy)))
                .unwrap()
                .permits_request()
        );

        let fixed_window = format!("{fixed_window:?}");
        let gcra = format!("{gcra:?}");

        assert_eq!(
            fixed_window.strip_prefix("MemoryStore "),
            gcra.strip_prefix("GcraStore ")
        );
        assert!(
            gcra.ends_with("poisoned_shards: 0, shard_state: [REDACTED], .. }"),
            "{gcra}"
        );
    }
}

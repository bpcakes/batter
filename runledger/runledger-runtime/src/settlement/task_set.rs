//! Loop-local task admission and join harvesting backed by [`TaskRegistry`].

use super::{SharedJoin, TaskRegistry};
use futures_util::{StreamExt, stream::FuturesUnordered, task::noop_waker_ref};
use std::{
    collections::HashMap,
    future::Future,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};
use tokio::task::{AbortHandle, Id, JoinError};

type Joined<T> = (Id, Result<T, Arc<JoinError>>);

struct TaskWait<T: Clone> {
    id: Id,
    join: SharedJoin<T>,
}

impl<T: Clone> Future for TaskWait<T> {
    type Output = Joined<T>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let id = self.id;
        Pin::new(&mut self.join).poll(cx).map(|result| (id, result))
    }
}

/// Native loop-local admission and waiting, with joins independently retained above it.
pub(crate) struct TaskSet<T: Clone + Send + Sync + 'static> {
    registry: TaskRegistry,
    name: &'static str,
    pending: FuturesUnordered<TaskWait<T>>,
    aborts: HashMap<Id, AbortHandle>,
}

impl<T: Clone + Send + Sync + 'static> TaskSet<T> {
    pub(crate) fn new() -> Self {
        Self::with_registry(TaskRegistry::default(), "native_task")
    }

    pub(crate) fn with_registry(registry: TaskRegistry, name: &'static str) -> Self {
        Self {
            registry,
            name,
            pending: FuturesUnordered::new(),
            aborts: HashMap::new(),
        }
    }

    pub(crate) fn registry(&self) -> TaskRegistry {
        self.registry.clone()
    }

    pub(crate) fn spawn<F>(&mut self, future: F) -> AbortHandle
    where
        F: Future<Output = T> + Send + 'static,
    {
        let join = self.registry.spawn(self.name, future);
        let abort = join.abort.clone();
        let id = abort.id();
        self.pending.push(TaskWait { id, join });
        self.aborts.insert(id, abort.clone());
        abort
    }

    pub(crate) fn len(&self) -> usize {
        self.aborts.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.aborts.is_empty()
    }

    pub(crate) fn abort_all(&self) {
        let mut state = self
            .registry
            .0
            .state
            .lock()
            .expect("task registry is not poisoned");
        for (id, abort) in &self.aborts {
            if !abort.is_finished() {
                if let Some(entry) = state.entries.get_mut(id) {
                    entry.aborted = true;
                }
                abort.abort();
            }
        }
    }

    fn poll_next(&mut self, cx: &mut Context<'_>) -> Poll<Option<Joined<T>>> {
        let result = self.pending.poll_next_unpin(cx);
        if let Poll::Ready(Some((id, _))) = &result {
            self.aborts.remove(id);
        }
        result
    }

    pub(crate) async fn join_next(&mut self) -> Option<Result<T, Arc<JoinError>>> {
        std::future::poll_fn(|cx| self.poll_next(cx))
            .await
            .map(|(_, result)| result)
    }

    pub(crate) async fn join_next_with_id(&mut self) -> Option<Result<(Id, T), Arc<JoinError>>> {
        std::future::poll_fn(|cx| self.poll_next(cx))
            .await
            .map(|(id, result)| result.map(|value| (id, value)))
    }

    pub(crate) fn try_join_next(&mut self) -> Option<Result<T, Arc<JoinError>>> {
        let next = std::future::poll_fn(|cx| self.poll_next(cx));
        let next = tokio::task::unconstrained(next);
        tokio::pin!(next);
        match next.poll(&mut Context::from_waker(noop_waker_ref())) {
            Poll::Ready(result) => result.map(|(_, result)| result),
            Poll::Pending => None,
        }
    }
}

impl<T: Clone + Send + Sync + 'static> Drop for TaskSet<T> {
    fn drop(&mut self) {
        self.abort_all();
    }
}

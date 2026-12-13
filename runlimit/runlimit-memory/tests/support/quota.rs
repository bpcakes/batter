use std::{
    pin::pin,
    task::{Context, Poll, Waker},
};

use runlimit_core::{BatchDecisionView, Check, DecisionView, Limiter};

pub(super) fn poll_ready<F: Future>(future: F) -> F::Output {
    match pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(value) => value,
        Poll::Pending => panic!("memory checks complete on their first poll"),
    }
}

pub(super) fn consume_last_allowance<L: Limiter>(
    limiter: &L,
    check: &Check<'_, L::Policy>,
    batch: bool,
) {
    let checks = std::slice::from_ref(check);
    let first_allowance = if batch {
        match poll_ready(limiter.check_all(checks)).unwrap().view() {
            BatchDecisionView::Allowed {
                allowances: [allowance],
            } => *allowance,
            other => panic!("the first one-check batch is allowed: {other:?}"),
        }
    } else {
        match poll_ready(limiter.check(check)).unwrap().view() {
            DecisionView::Allowed { allowance } => allowance,
            other => panic!("the first check is allowed: {other:?}"),
        }
    };
    assert_eq!(first_allowance.available(), 0);
}

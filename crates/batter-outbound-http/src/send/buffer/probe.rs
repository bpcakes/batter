use std::cell::RefCell;

#[derive(Debug, PartialEq, Eq)]
pub(in crate::send) struct Released {
    held: Vec<u8>,
    allocated: usize,
    all_zero: bool,
}

thread_local! {
    static RELEASES: RefCell<Vec<Released>> = const { RefCell::new(Vec::new()) };
}

pub(super) fn record(held: Vec<u8>, allocation: &[u8]) {
    if allocation.is_empty() {
        return;
    }
    let released = Released {
        held,
        allocated: allocation.len(),
        all_zero: allocation.iter().all(|byte| *byte == 0),
    };
    RELEASES.with_borrow_mut(|releases| releases.push(released));
}

pub(in crate::send) fn take() -> Vec<Released> {
    RELEASES.take()
}

pub(in crate::send) fn wiped(held: &[u8], allocated: usize) -> Released {
    Released {
        held: held.to_vec(),
        allocated,
        all_zero: true,
    }
}

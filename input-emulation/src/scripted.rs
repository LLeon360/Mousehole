//! Lets a test see what the dummy backend is asked to emulate, separately for each thread, so that
//! several computers can be simulated in one process.

use std::{cell::RefCell, sync::Arc};

use input_event::Event;

pub trait Sink: Send + Sync {
    fn consume(&self, event: Event);
}

thread_local! {
    static SINK: RefCell<Option<Arc<dyn Sink>>> = const { RefCell::new(None) };
}

pub fn install(sink: Arc<dyn Sink>) {
    SINK.set(Some(sink));
}

pub(crate) fn installed() -> Option<Arc<dyn Sink>> {
    SINK.with_borrow(|s| s.clone())
}

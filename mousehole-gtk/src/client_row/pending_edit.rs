use std::cell::RefCell;
use std::time::Duration;

use gtk::glib;

/// How long the user has to stop typing before a change is sent.
const TYPING_PAUSE: Duration = Duration::from_millis(800);

/// An edit of a text field that has not been sent to the daemon.
///
/// For each change the daemon looks up a name and saves the configuration, on the thread that
/// also forwards the mouse. It should not do that for every key.
#[derive(Default)]
pub struct PendingEdit(RefCell<Option<glib::SourceId>>);

impl PendingEdit {
    /// The user changed the text. Runs `send` once there is no further change for a while; it has
    /// to call [`Self::take`].
    pub fn start(&self, send: impl FnOnce() + 'static) {
        self.take();
        let timer = glib::timeout_add_local_once(TYPING_PAUSE, send);
        self.0.replace(Some(timer));
    }

    pub fn is_pending(&self) -> bool {
        self.0.borrow().is_some()
    }

    /// Stop waiting. Returns whether there was something to send.
    pub fn take(&self) -> bool {
        let timer = self.0.take();
        let pending = timer.is_some();
        if let Some(timer) = timer {
            timer.remove();
        }
        pending
    }
}

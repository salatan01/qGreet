//! `sd_notify` integration. A missing socket (normal when run by hand) is not an
//! error and is only logged at debug level.

use sd_notify::NotifyState;

pub fn ready() {
    send(&[NotifyState::Ready], "READY=1");
}

pub fn status(message: &str) {
    send(&[NotifyState::Status(message)], "STATUS");
}

pub fn stopping() {
    send(&[NotifyState::Stopping], "STOPPING=1");
}

fn send(states: &[NotifyState<'_>], what: &str) {
    if let Err(error) = sd_notify::notify(states) {
        tracing::debug!(%error, what, "sd_notify failed; continuing");
    }
}

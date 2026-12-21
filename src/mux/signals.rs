//! What the system says to end the server with: Unix's signals, or on
//! Windows the computer closing down or you signing out. The server then
//! quits as `kill-server` has it do, its layout saved.

use super::server::Event;
use tokio::sync::mpsc;

#[cfg(windows)]
pub(super) fn quit_on_one(tx: mpsc::UnboundedSender<Event>) {
    tokio::spawn(
        async move { switchboard_sys::aio::shut_down().await && tx.send(Event::Quit).is_ok() },
    );
}

#[cfg(unix)]
pub(super) fn quit_on_one(tx: mpsc::UnboundedSender<Event>) {
    use tokio::signal::unix::{SignalKind, signal};
    for kind in [
        SignalKind::terminate(),
        SignalKind::interrupt(),
        SignalKind::hangup(),
    ] {
        let tx = tx.clone();
        if let Ok(mut s) = signal(kind) {
            tokio::spawn(async move {
                s.recv().await;
                let _ = tx.send(Event::Quit);
            });
        }
    }
}

//! Sway IPC modules (`sway/mode`, `sway/workspaces`, `sway/language`).
//!
//! Each module owns a background worker that talks to sway over its IPC socket
//! and forwards plain data to the GTK main thread through
//! [`waybar_core::bridge`]. Widgets are only ever touched in the main thread.

mod language;
mod mode;
mod workspaces;
mod xkb;

pub use language::register as register_language;
pub use mode::register as register_mode;
pub use workspaces::register as register_workspaces;

/// True when a sway IPC error means the connection is unusable.
///
/// `EventStream` keeps yielding these immediately once the socket is dead
/// (EOF, read error or a magic desync), so treating them as retryable would
/// spin the worker at 100% CPU and flood the log. The workers therefore stop
/// instead of looping; the bar recreates the module on the next rebuild.
pub(crate) fn is_fatal_ipc_error(err: &swayipc_async::Error) -> bool {
    matches!(
        err,
        swayipc_async::Error::Io(_) | swayipc_async::Error::InvalidMagic(_)
    )
}

#[cfg(test)]
mod tests {
    use super::is_fatal_ipc_error;
    use swayipc_async::Error;

    #[test]
    fn transport_errors_are_fatal() {
        assert!(is_fatal_ipc_error(&Error::Io(
            std::io::ErrorKind::UnexpectedEof.into()
        )));
        assert!(is_fatal_ipc_error(&Error::InvalidMagic(*b"foobar")));
    }

    #[test]
    fn protocol_errors_are_recoverable() {
        assert!(!is_fatal_ipc_error(&Error::CommandFailed("nope".into())));
        assert!(!is_fatal_ipc_error(&Error::SubscriptionFailed(
            "nope".into()
        )));
    }
}

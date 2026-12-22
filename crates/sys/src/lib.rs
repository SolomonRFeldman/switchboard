//! What the rest of Switchboard asks of the operating system by Unix's
//! names: a socket at a path, a file's mode, a process ended. On Unix these
//! are the standard library's own, given at these paths, and a few calls to
//! libc; on Windows each is answered by what Windows has for it, so a module
//! that listens on a socket or keeps a file private is written once, with no
//! `cfg` of its own. What the desktop does differently (secrets, the
//! clipboard, notifications) is `switchboard`'s src/platform, not this.
//!
//! - `net`: sockets at a path, blocking; `aio` (the `async` feature) the
//!   same for a tokio task.
//! - `fs`: modes, links and what a file is.
//! - `process`: whether a process is running, and ending one.
//! - `handles`: a socket by its number, for handing it to another program.

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub use unix::*;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::*;

/// `canonicalize` on a path itself.
pub trait RealPath {
    /// The path's real one, every link in it followed (`canonicalize`).
    fn real_path(&self) -> std::io::Result<std::path::PathBuf>;
}

impl RealPath for std::path::Path {
    fn real_path(&self) -> std::io::Result<std::path::PathBuf> {
        canonicalize(self)
    }
}

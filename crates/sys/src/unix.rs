//! Unix answers by its own names.

pub use std::os::unix::{ffi, net};

pub mod fs {
    //! std's own, and what a mode says of every file, which here is nothing.
    pub use std::os::unix::fs::*;
    pub const ALWAYS: u32 = 0;

    /// Sets when a file or folder was last written.
    pub fn set_modified(
        path: impl AsRef<std::path::Path>,
        at: std::time::SystemTime,
    ) -> std::io::Result<()> {
        std::fs::File::open(path)?.set_modified(at)
    }
}

/// A socket at a path, for a tokio task.
#[cfg(feature = "async")]
pub mod aio {
    pub use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
    pub use tokio::net::{UnixListener, UnixStream};

    /// Says to the peer that nothing more will be written.
    pub fn shut_write(stream: &UnixStream) {
        use std::os::fd::AsRawFd;
        // SAFETY: shuts the writing half of a socket held here.
        unsafe { libc::shutdown(stream.as_raw_fd(), libc::SHUT_WR) };
    }
}

pub mod process {
    pub use std::os::unix::process::*;

    /// Has a program outlive the terminal it is started from: in a session
    /// of its own (`setsid`), so closing the terminal doesn't hang it up.
    pub fn detach(command: &mut std::process::Command) -> &mut std::process::Command {
        // SAFETY: setsid is async-signal-safe, so it may run between fork
        // and exec; it fails only for a process group leader, which a child
        // just forked is not.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            })
        }
    }

    /// The `fn(i32)` to run, null before any.
    static ON_END: std::sync::atomic::AtomicPtr<()> =
        std::sync::atomic::AtomicPtr::new(std::ptr::null_mut());

    extern "C" fn ending(signal: libc::c_int) {
        let then = ON_END.load(std::sync::atomic::Ordering::SeqCst);
        if !then.is_null() {
            // SAFETY: only ever set from a `fn(i32)`.
            let then = unsafe { std::mem::transmute::<*mut (), fn(i32)>(then) };
            then(signal);
        }
    }

    /// Runs `then` when the terminal hangs up or the process is asked to
    /// end (SIGHUP, SIGTERM), in place of ending it, and with
    /// `interrupts` on Ctrl-C too (SIGINT), given the signal's number.
    /// A later call's `then` takes the place of one before. It runs in a
    /// signal handler, so it does only what one may: atomics, a `write`, a
    /// `kill`.
    pub fn on_end(interrupts: bool, then: fn(i32)) {
        ON_END.store(then as *mut (), std::sync::atomic::Ordering::SeqCst);
        let signals = [libc::SIGHUP, libc::SIGTERM, libc::SIGINT];
        for signal in &signals[..if interrupts { 3 } else { 2 }] {
            // SAFETY: a handler that only calls `then`, as said above.
            unsafe {
                libc::signal(*signal, ending as *const () as libc::sighandler_t);
            }
        }
    }

    /// Ends this process as `signal` would have, from `on_end`'s `then`.
    pub fn end_as(signal: i32) {
        // SAFETY: the signal's own action put back and the signal sent
        // again; both are async-signal-safe.
        unsafe {
            libc::signal(signal, libc::SIG_DFL);
            libc::raise(signal);
        }
    }

    /// The process that started this one.
    pub fn parent() -> Option<u32> {
        // SAFETY: getppid only reads the process's own state.
        u32::try_from(unsafe { libc::getppid() }).ok()
    }

    /// Leaves Ctrl-C to the program this one started and waits for.
    pub fn ignore_interrupts() {
        // SAFETY: setting a signal's disposition.
        unsafe {
            libc::signal(libc::SIGINT, libc::SIG_IGN);
        }
    }

    /// Has a pipe closed by what reads it (`| head`) end this process
    /// quietly, as other programs do, rather than be an error.
    pub fn end_with_the_pipe() {
        // SAFETY: setting a signal's disposition back to its default.
        unsafe {
            libc::signal(libc::SIGPIPE, libc::SIG_DFL);
        }
    }

    fn signal(pid: i64, group: bool, signal: libc::c_int) -> bool {
        let Some(pid) = libc::pid_t::try_from(pid).ok().filter(|p| *p > 0) else {
            return false;
        };
        // SAFETY: a signal to the process, or the group it leads.
        unsafe { libc::kill(if group { -pid } else { pid }, signal) == 0 }
    }

    /// Asks a process to end (SIGTERM). Whether it was there to ask.
    pub fn terminate(pid: i64) -> bool {
        signal(pid, false, libc::SIGTERM)
    }

    /// Ends a process at once (SIGKILL).
    pub fn kill(pid: i64) -> bool {
        signal(pid, false, libc::SIGKILL)
    }

    /// Asks a process that leads a group, and the group, to end.
    pub fn terminate_group(pid: i64) -> bool {
        signal(pid, true, libc::SIGTERM)
    }

    /// Ends a process that leads a group, and the group, at once.
    pub fn kill_group(pid: i64) -> bool {
        signal(pid, true, libc::SIGKILL)
    }

    /// Whether a process is running: `kill(pid, 0)`, EPERM counting as
    /// running, since it is there but someone else's.
    pub fn is_alive(pid: i64) -> bool {
        let Some(pid) = libc::pid_t::try_from(pid).ok().filter(|p| *p > 0) else {
            return false;
        };
        // SAFETY: signal 0 only asks whether the process is there.
        let r = unsafe { libc::kill(pid, 0) };
        r == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
}

/// Whether a file, by its own metadata (`symlink_metadata`), is a socket.
pub fn is_socket(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::FileTypeExt;
    meta.file_type().is_socket()
}

/// Whether a file is a program that can be started.
pub fn is_program(path: &std::path::Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// The files `name` may be in a folder of the PATH.
pub fn program_names(dir: &std::path::Path, name: &str) -> Vec<std::path::PathBuf> {
    vec![dir.join(name)]
}

/// What tells a file from every other whatever it is called, a link
/// followed: its disk and its number there.
pub fn file_id(path: &std::path::Path) -> std::io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).map(|m| (m.dev(), m.ino()))
}

/// Whether a file is your own account's.
pub fn is_yours(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: geteuid only reads the process's user id.
    meta.uid() == unsafe { libc::geteuid() }
}

/// A path's real one, every link in it followed.
pub fn canonicalize(path: impl AsRef<std::path::Path>) -> std::io::Result<std::path::PathBuf> {
    std::fs::canonicalize(path)
}

/// Whether starting a program failed only because its file is still open
/// for writing ("text file busy").
pub fn is_busy(e: &std::io::Error) -> bool {
    e.raw_os_error() == Some(libc::ETXTBSY)
}

/// Puts the program `new` at `target` in one step, which may be running.
pub fn replace_program(new: &std::path::Path, target: &std::path::Path) -> std::io::Result<()> {
    std::fs::rename(new, target)
}

/// Fills `bytes` with the system's own randomness.
pub fn random(bytes: &mut [u8]) -> std::io::Result<()> {
    use std::io::Read;
    std::fs::File::open("/dev/urandom")?.read_exact(bytes)
}

/// A number that is this user's alone, for a name others can't clash with.
pub fn user_id() -> u32 {
    // SAFETY: geteuid only reads the process's user id.
    unsafe { libc::geteuid() }
}

/// Opening a file itself, never what a link there points at, and never
/// waiting on one that isn't a file.
pub trait NoLinks {
    fn no_links(&mut self) -> &mut Self;
}

impl NoLinks for std::fs::OpenOptions {
    fn no_links(&mut self) -> &mut Self {
        std::os::unix::fs::OpenOptionsExt::custom_flags(self, libc::O_NOFOLLOW | libc::O_NONBLOCK)
    }
}

/// Whether something was typed (or the input ended) within `wait`.
pub fn typed_within(wait: std::time::Duration) -> bool {
    let mut fd = libc::pollfd {
        fd: 0,
        events: libc::POLLIN,
        revents: 0,
    };
    let millis = libc::c_int::try_from(wait.as_millis()).unwrap_or(libc::c_int::MAX);
    // SAFETY: poll reads one pollfd that lives through the call.
    unsafe { libc::poll(&mut fd, 1, millis) != 0 }
}

/// The one-minute load average, 0 where it can't be read.
pub fn load() -> f64 {
    let mut load = [0f64; 3];
    // SAFETY: getloadavg writes at most the 3 samples asked for.
    let read = unsafe { libc::getloadavg(load.as_mut_ptr(), 3) };
    if read > 0 { load[0] } else { 0.0 }
}

/// Whether stdin holds data to pass on: a pipe, a socket (as Claude Code
/// hands a hook its JSON) or a regular file, not a terminal or a device.
pub fn stdin_is_data() -> bool {
    is_data(libc::STDIN_FILENO)
}

/// `stdin_is_data` for any descriptor.
pub fn is_data(fd: libc::c_int) -> bool {
    // SAFETY: fstat only fills the struct it is given; a closed descriptor
    // is an error, not undefined.
    let st = unsafe {
        let mut st: libc::stat = std::mem::zeroed();
        if libc::fstat(fd, &mut st) != 0 {
            return false;
        }
        st
    };
    let kind = st.st_mode & libc::S_IFMT;
    kind == libc::S_IFIFO || kind == libc::S_IFREG || kind == libc::S_IFSOCK
}

/// A descriptor by its number, for what one server hands the build that
/// takes its place, which finds it open under the same one.
pub mod handles {
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd};

    /// What has a number to hand over.
    pub trait Numbered {
        fn number(&self) -> i32;
    }

    impl<T: AsRawFd> Numbered for T {
        fn number(&self) -> i32 {
            self.as_raw_fd()
        }
    }

    /// A connection taken up by its number.
    ///
    /// # Safety
    /// It is an open socket, and nothing else in this process owns it.
    pub unsafe fn stream(number: i32) -> io::Result<super::net::UnixStream> {
        // SAFETY: the caller's word.
        Ok(unsafe { super::net::UnixStream::from_raw_fd(number) })
    }

    /// A listening socket taken up by its number.
    ///
    /// # Safety
    /// As `stream`.
    pub unsafe fn listener(number: i32) -> io::Result<super::net::UnixListener> {
        // SAFETY: the caller's word.
        Ok(unsafe { super::net::UnixListener::from_raw_fd(number) })
    }
}

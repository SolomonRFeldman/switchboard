//! The attached terminal on Unix (src/mux/client.rs): its descriptors, its
//! termios settings, and the signals that say it was resized or hung up.

use std::fs::File;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::fd::{AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::process::ExitCode;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Mutex, Once, mpsc};

use anyhow::{Context, Result, bail};
use switchboard_sys::net::UnixStream;

use super::*;
use crate::settings::Key;

/// The signals the client catches: a resize, and those that would end it
/// with the terminal still raw.
pub(super) const CAUGHT: [libc::c_int; 5] = [
    libc::SIGWINCH,
    libc::SIGTERM,
    libc::SIGHUP,
    libc::SIGINT,
    libc::SIGQUIT,
];

/// The terminal while it is attached: its descriptor for output and the
/// settings to put back on its input. `None` once it is back, so the screen
/// is no longer written.
pub(super) struct Attached {
    input: RawFd,
    output: RawFd,
    saved: libc::termios,
    /// Whether `KEYS_ON` was asked, so `KEYS_OFF` takes it back.
    keys: bool,
}

pub(super) static ATTACHED: Mutex<Option<Attached>> = Mutex::new(None);

/// The pipe's writing end, for the signal handler; -1 when none is set.
pub(super) static SIGNAL_FD: AtomicI32 = AtomicI32::new(-1);

pub(super) static PANIC_HOOK: Once = Once::new();

/// Attaches this terminal to `session` (the server's default when `None`),
/// starting the server when none runs, until the server says to end.
///
/// Inside a Switchboard pane (`SWITCHBOARD` names a server that answers) it
/// refuses, since a workspace drawn inside its own pane feeds on itself;
/// `SWITCHBOARD_NESTED=1` attaches anyway. A signal that ends it gives the
/// shell's code for one, 128 and its number; the server going away is an
/// error.
pub fn attach(session: Option<String>) -> Result<ExitCode> {
    if !is_tty(libc::STDIN_FILENO) || !is_tty(libc::STDOUT_FILENO) {
        bail!("switchboard needs a terminal");
    }
    if inside_switchboard(
        std::env::var_os("SWITCHBOARD").as_deref(),
        std::env::var_os("SWITCHBOARD_NESTED").as_deref(),
    ) {
        bail!("already inside Switchboard");
    }
    let stream = socket::connect_or_start()?;
    // Caught before the size is read and the terminal made raw, so a resize
    // in between is still sent and a signal still puts the terminal back.
    let (signals, signal_pipe) =
        Signals::install().context("couldn't set up the signal handlers")?;
    let size = measure(libc::STDOUT_FILENO);
    let term = attaching_as(|name| std::env::var(name).ok());
    let keys = crate::settings::is_on(Key::EXTENDED_KEYS);
    POINTER.store(
        crate::mux::graphics::pointer_shapes(&term),
        Ordering::Relaxed,
    );
    let terminal = Terminal::enter(libc::STDIN_FILENO, libc::STDOUT_FILENO, keys)
        .context("couldn't set up the terminal")?;
    let hello = ClientMsg::Attach {
        session,
        cols: size.cols,
        rows: size.rows,
        term,
        xpixel: size.xpixel,
        ypixel: size.ypixel,
        cwd: std::env::current_dir()
            .ok()
            .map(|d| d.to_string_lossy().into_owned()),
    };
    let end = run(stream, libc::STDIN_FILENO, hello, signal_pipe, size, || {
        measure(libc::STDOUT_FILENO)
    });
    drop(terminal);
    drop(signals);
    match end {
        End::Exit(message) => {
            if let Some(message) = message {
                println!("{message}");
            }
            Ok(ExitCode::SUCCESS)
        }
        End::StdinClosed | End::TerminalGone => Ok(ExitCode::SUCCESS),
        End::ServerGone => bail!("the server went away"),
        End::Signal(sig) => Ok(ExitCode::from(128 + sig.clamp(0, 127) as u8)),
    }
}

/// Moves bytes between the terminal and the server until one side ends:
/// sends `hello`, then reads `input` (a terminal descriptor, duplicated so
/// its thread owns what it reads from), writes the server's output to the
/// attached terminal, and sends a resize for each SIGWINCH read from
/// `signals` when `measure` gives a size other than the last one sent.
pub(super) fn run(
    stream: UnixStream,
    input: RawFd,
    hello: ClientMsg,
    signals: File,
    size: Size,
    measure: impl Fn() -> Size + Send + 'static,
) -> End {
    let (Ok(writer), Ok(reader)) = (stream.try_clone(), stream.try_clone()) else {
        return End::ServerGone;
    };
    let writer = Arc::new(Mutex::new(writer));
    if send(&writer, &hello).is_err() {
        return End::ServerGone;
    }
    // SAFETY: `input` is open for the length of this call, and the
    // duplicate is the thread's own.
    let Ok(input) = unsafe { BorrowedFd::borrow_raw(input) }.try_clone_to_owned() else {
        return End::StdinClosed;
    };
    let (tx, rx) = mpsc::channel();

    let (to_server, done) = (Arc::clone(&writer), tx.clone());
    std::thread::spawn(move || {
        let _ = done.send(pump_input(FdReader(input), &to_server));
    });
    let done = tx.clone();
    std::thread::spawn(move || {
        let _ = done.send(pump_output(reader, write_screen));
    });
    let (to_server, done) = (Arc::clone(&writer), tx);
    std::thread::spawn(move || {
        if let Some(end) = pump_signals(signals, measure, &to_server, size) {
            let _ = done.send(end);
        }
    });

    // The input and output threads always say why they stopped, so this
    // only fails if both have died without a word.
    let end = rx.recv().unwrap_or(End::ServerGone);
    if end.detaches() {
        let _ = send(&writer, &ClientMsg::Detach);
    }
    // Ends the output thread; the input thread is left reading the
    // terminal, and goes with the process.
    let _ = stream.shutdown(Shutdown::Both);
    end
}

/// Reads signal numbers from the pipe. Several resizes read together are
/// one measurement; a size the server already has isn't sent again. Any
/// other signal ends the attachment. `None` when the pipe closes, as it does
/// once the attachment is over.
pub(super) fn pump_signals<R: Read, W: Write>(
    mut pipe: R,
    measure: impl Fn() -> Size,
    sock: &Mutex<W>,
    mut last: Size,
) -> Option<End> {
    let mut buf = [0u8; 64];
    loop {
        let n = match pipe.read(&mut buf) {
            Ok(0) => return None,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        };
        let got = &buf[..n];
        if let Some(&sig) = got.iter().find(|&&b| b as libc::c_int != libc::SIGWINCH) {
            return Some(End::Signal(sig as libc::c_int));
        }
        let now = measure();
        if now != last {
            let resize = ClientMsg::Resize {
                cols: now.cols,
                rows: now.rows,
                xpixel: now.xpixel,
                ypixel: now.ypixel,
            };
            if send(sock, &resize).is_err() {
                return Some(End::ServerGone);
            }
            last = now;
        }
    }
}

pub(super) fn is_tty(fd: RawFd) -> bool {
    // SAFETY: isatty only looks at the descriptor.
    unsafe { libc::isatty(fd) == 1 }
}

/// A terminal's size in columns and rows, or the usual 80 by 24 when it
/// won't say (or says zero, as some do before their window is drawn).
pub(super) fn window_size(fd: RawFd) -> (u16, u16) {
    size_of(fd).unwrap_or(DEFAULT_SIZE)
}

/// The size in cells, as `window_size`, with the window's pixels, 0 when
/// the terminal doesn't say them.
pub(super) fn measure(fd: RawFd) -> Size {
    let (cols, rows) = window_size(fd);
    let (xpixel, ypixel) = winsize(fd).map_or((0, 0), |ws| (ws.ws_xpixel, ws.ws_ypixel));
    Size {
        cols,
        rows,
        xpixel,
        ypixel,
    }
}

pub(super) fn winsize(fd: RawFd) -> Option<libc::winsize> {
    // SAFETY: TIOCGWINSZ fills the winsize it is given.
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    if unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut ws) } != 0 {
        return None;
    }
    Some(ws)
}

pub(super) fn size_of(fd: RawFd) -> Option<(u16, u16)> {
    let ws = winsize(fd)?;
    (ws.ws_col > 0 && ws.ws_row > 0).then_some((ws.ws_col, ws.ws_row))
}

/// The settings `cfmakeraw` gives: no line editing, echo, signals from keys
/// or translation of what is typed or written, eight-bit characters. A read
/// waits for one byte and no longer, which `cfmakeraw` sets on Linux and
/// leaves to the system elsewhere.
pub(super) fn raw_mode(saved: &libc::termios) -> libc::termios {
    let mut raw = *saved;
    // SAFETY: cfmakeraw only changes the struct it is given.
    unsafe { libc::cfmakeraw(&mut raw) };
    raw.c_cc[libc::VMIN] = 1;
    raw.c_cc[libc::VTIME] = 0;
    raw
}

/// The terminal set up for attaching; dropping it puts it back.
pub(super) struct Terminal;

impl Terminal {
    /// Saves `input`'s settings, makes it raw and turns the modes in `ENTER`
    /// on through `output`, and with `keys` asks for `KEYS_ON`. Any failure
    /// on the way puts back what was done.
    pub(super) fn enter(input: RawFd, output: RawFd, keys: bool) -> io::Result<Terminal> {
        // SAFETY: tcgetattr fills the termios it is given.
        let mut saved: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(input, &mut saved) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let raw = raw_mode(&saved);
        PANIC_HOOK.call_once(|| {
            let previous = std::panic::take_hook();
            std::panic::set_hook(Box::new(move |info| {
                restore_terminal();
                previous(info);
            }));
        });
        *ATTACHED.lock().unwrap_or_else(|e| e.into_inner()) = Some(Attached {
            input,
            output,
            saved,
            keys,
        });
        let terminal = Terminal;
        // SAFETY: tcsetattr reads the termios it is given.
        if unsafe { libc::tcsetattr(input, libc::TCSANOW, &raw) } != 0 {
            return Err(io::Error::last_os_error());
        }
        write_screen(ENTER)?;
        if keys {
            write_screen(KEYS_ON)?;
        }
        Ok(terminal)
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        restore_terminal();
    }
}

/// Puts the attached terminal back, once: the modes off, the normal screen,
/// the settings it had. Nothing is written to it after.
pub(super) fn restore_terminal() {
    let mut attached = ATTACHED.lock().unwrap_or_else(|e| e.into_inner());
    let Some(term) = attached.take() else {
        return;
    };
    // A terminal that has gone (its window closed) can't be put back, and
    // there is no one to tell.
    if term.keys {
        let _ = write_fd(term.output, KEYS_OFF);
    }
    let _ = write_fd(term.output, LEAVE);
    if POINTER.load(Ordering::Relaxed) {
        let _ = write_fd(term.output, &crate::ui::pointer::Pointer::Text.osc());
    }
    // SAFETY: tcsetattr reads the termios it is given.
    unsafe { libc::tcsetattr(term.input, libc::TCSANOW, &term.saved) };
}

/// Writes to the attached terminal, all of it before returning; an error once
/// the terminal has been put back.
pub(super) fn write_screen(bytes: &[u8]) -> io::Result<()> {
    let attached = ATTACHED.lock().unwrap_or_else(|e| e.into_inner());
    match attached.as_ref() {
        Some(term) => write_fd(term.output, bytes),
        None => Err(io::Error::new(
            io::ErrorKind::BrokenPipe,
            "the terminal has been put back",
        )),
    }
}

/// Writes all of `bytes` to a descriptor, unbuffered. One left non-blocking
/// by a program run before (Node leaves a terminal so) is waited on rather
/// than given up on.
pub(super) fn write_fd(fd: RawFd, mut bytes: &[u8]) -> io::Result<()> {
    while !bytes.is_empty() {
        // SAFETY: writes from a slice that outlives the call.
        let n = unsafe { libc::write(fd, bytes.as_ptr().cast(), bytes.len()) };
        if n > 0 {
            bytes = &bytes[n as usize..];
            continue;
        }
        if n == 0 {
            return Err(io::Error::from(io::ErrorKind::WriteZero));
        }
        let e = io::Error::last_os_error();
        match e.kind() {
            io::ErrorKind::Interrupted => {}
            io::ErrorKind::WouldBlock => wait_for(fd, libc::POLLOUT),
            _ => return Err(e),
        }
    }
    Ok(())
}

/// Waits until a descriptor can be read or written (`events`).
pub(super) fn wait_for(fd: RawFd, events: libc::c_short) {
    let mut pfd = libc::pollfd {
        fd,
        events,
        revents: 0,
    };
    // SAFETY: polls the one pollfd given. An error (a signal) just returns,
    // and the caller tries again.
    unsafe { libc::poll(&mut pfd, 1, -1) };
}

/// A terminal read straight from its descriptor, a read giving what one
/// `read` gives, so each keypress is sent as soon as it arrives.
pub(super) struct FdReader(OwnedFd);

impl Read for FdReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            // SAFETY: reads into a slice that outlives the call.
            let n = unsafe { libc::read(self.0.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if n >= 0 {
                return Ok(n as usize);
            }
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::WouldBlock {
                wait_for(self.0.as_raw_fd(), libc::POLLIN);
                continue;
            }
            return Err(e);
        }
    }
}

/// The signal handlers in place while attached; dropping it puts back the
/// ones there were and closes the pipe, which ends the thread reading it.
pub(super) struct Signals {
    _write: OwnedFd,
    old: Vec<(libc::c_int, libc::sigaction)>,
}

impl Signals {
    /// Catches `CAUGHT`, each written as a byte to a pipe whose reading end
    /// is returned.
    pub(super) fn install() -> io::Result<(Signals, File)> {
        let (read, write) = signal_pipe()?;
        SIGNAL_FD.store(write.as_raw_fd(), Ordering::SeqCst);
        let mut signals = Signals {
            _write: write,
            old: Vec::new(),
        };
        for sig in CAUGHT {
            // SAFETY: the action is filled before it is used, and the
            // handler does only what a handler may (see `on_signal`).
            let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
            action.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
            action.sa_flags = libc::SA_RESTART;
            let mut old: libc::sigaction = unsafe { std::mem::zeroed() };
            let ok = unsafe {
                libc::sigemptyset(&mut action.sa_mask);
                libc::sigaction(sig, &action, &mut old)
            } == 0;
            if !ok {
                // Dropping `signals` puts back those already caught.
                return Err(io::Error::last_os_error());
            }
            signals.old.push((sig, old));
        }
        Ok((signals, File::from(read)))
    }
}

impl Drop for Signals {
    fn drop(&mut self) {
        for (sig, old) in self.old.drain(..) {
            // SAFETY: puts back the action sigaction gave.
            unsafe { libc::sigaction(sig, &old, std::ptr::null_mut()) };
        }
        SIGNAL_FD.store(-1, Ordering::SeqCst);
    }
}

/// A pipe for the signal handler: both ends closed on exec (std makes them
/// so as it opens them), so no program the process starts holds them, and
/// the writing end non-blocking, so a handler never waits on a pipe that is
/// full (the resizes already in it say enough).
pub(super) fn signal_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let (read, write) = io::pipe()?;
    let (read, write) = (OwnedFd::from(read), OwnedFd::from(write));
    // SAFETY: fcntl reads and sets the flags of a descriptor owned here.
    let flags = unsafe { libc::fcntl(write.as_raw_fd(), libc::F_GETFL) };
    if flags < 0
        || unsafe { libc::fcntl(write.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok((read, write))
}

/// Writes the signal's number to the pipe. Only async-signal-safe work: an
/// atomic load and a `write`, with `errno` kept as it was for the code the
/// signal interrupted.
pub(super) extern "C" fn on_signal(sig: libc::c_int) {
    let fd = SIGNAL_FD.load(Ordering::SeqCst);
    if fd < 0 {
        return;
    }
    // SAFETY: errno is this thread's; the byte outlives the write.
    unsafe {
        let errno = errno_location();
        let saved = *errno;
        let byte = sig as u8;
        libc::write(fd, (&byte as *const u8).cast(), 1);
        *errno = saved;
    }
}

#[cfg(target_os = "linux")]
pub(super) unsafe fn errno_location() -> *mut libc::c_int {
    // SAFETY: always valid for the calling thread.
    unsafe { libc::__errno_location() }
}

#[cfg(not(target_os = "linux"))]
pub(super) unsafe fn errno_location() -> *mut libc::c_int {
    // SAFETY: always valid for the calling thread.
    unsafe { libc::__error() }
}

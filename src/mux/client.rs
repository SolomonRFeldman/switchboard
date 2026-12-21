//! The attached terminal: raw mode, the alternate screen, mouse, focus and
//! paste reporting on, and keys told apart (Ctrl-Shift-P from Ctrl-P) where
//! the terminal can; what is typed goes to the server, what the server
//! draws goes to the terminal; a resize is sent as it happens. However it
//! ends (detached, the server gone, a signal), the terminal is put back as
//! it was.
//!
//! The client knows nothing of keys or screens: the server parses what is
//! typed and draws every cell, as a tmux client only passes bytes along. So
//! it is three threads moving bytes. One reads the terminal and sends each
//! read as `Input`; one reads the server and writes each `Output` to the
//! terminal as it comes; one waits on a pipe that the signal handler writes
//! the signal's number to (a handler may do next to nothing, so the work is
//! done here), sending the new size on SIGWINCH and ending the attachment on
//! a signal that would otherwise kill the client with the terminal still
//! raw. The first thread to finish says why, and the main thread puts the
//! terminal back and reports it.
//!
//! Putting the terminal back happens once, from whichever comes first: the
//! guard's drop on the way out (a panic's unwinding included), or the panic
//! hook, which runs before unwinding so the panic's message lands on the
//! normal screen rather than on the alternate one about to be cleared. The
//! saved settings live in a static so both can reach them, and the screen
//! is written under the same lock, so nothing the server drew arrives after
//! the terminal is restored.

use std::io::{self, Read, Write};
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use switchboard_sys::net::UnixStream;

use super::proto::{self, ClientMsg, ServerMsg};
use super::socket;

#[cfg(unix)]
#[path = "client_unix.rs"]
mod os;
#[cfg(windows)]
#[path = "client_windows.rs"]
mod os;

pub use os::attach;

/// Turned on once the terminal is raw: the alternate screen, mouse presses
/// and drags in SGR form, focus in and out, and bracketed paste.
const ENTER: &[u8] = b"\x1b[?1049h\x1b[?1000h\x1b[?1002h\x1b[?1006h\x1b[?1004h\x1b[?2004h";

/// Everything `ENTER` turned on turned off, and what the server may have
/// turned on through its output (every-motion mouse for hover, a hidden
/// cursor, colors) with it, then back to the normal screen.
const LEAVE: &[u8] = b"\x1b[?1006l\x1b[?1003l\x1b[?1002l\x1b[?1000l\x1b[?1004l\x1b[?2004l\x1b[?25h\x1b[0m\x1b[?1049l";

/// Asked of the terminal after `ENTER` while the `extended_keys` setting is
/// on, as tmux's `extended-keys on` asked it: xterm's modifyOtherKeys at
/// level 2, and the kitty keyboard protocol's flags that tell keys apart
/// and report the shifted key (`CSI 91:123;4u` for Alt+Shift+[, `M-{`),
/// pushed onto its stack for the alternate screen. A terminal that knows
/// both uses kitty's; one that knows neither ignores them, and the keys
/// come as before. Either way the server reads every form (`input`).
const KEYS_ON: &[u8] = b"\x1b[>4;2m\x1b[>5u";

/// What `KEYS_ON` asked taken back: the flags popped off the alternate
/// screen's stack (so before `LEAVE` leaves it), modifyOtherKeys reset.
const KEYS_OFF: &[u8] = b"\x1b[<u\x1b[>4m";

/// How much is read from the terminal at once.
#[cfg(unix)]
const READ_SIZE: usize = 4096;

/// The size assumed when the terminal won't say.
const DEFAULT_SIZE: (u16, u16) = (80, 24);

/// A terminal's size: its columns and rows, and its window in pixels where
/// it says (0 where not), which gives the server the cell's size
/// (src/mux/terminal.rs).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Size {
    cols: u16,
    rows: u16,
    xpixel: u16,
    ypixel: u16,
}

impl Size {
    #[cfg(all(test, unix))]
    fn cells(cols: u16, rows: u16) -> Size {
        Size {
            cols,
            rows,
            xpixel: 0,
            ypixel: 0,
        }
    }
}

/// Whether the terminal takes `OSC 22`, whose pointer the server may have
/// made a hand (crates/ui/src/pointer.rs), so it is put back to the text beam as
/// the terminal is put back.
static POINTER: AtomicBool = AtomicBool::new(false);

/// Why an attachment ended.
#[derive(Debug, PartialEq, Eq)]
enum End {
    /// The server said to end, with this to say.
    Exit(Option<String>),
    /// The terminal's input ended (or failed).
    StdinClosed,
    /// The terminal couldn't be written to.
    TerminalGone,
    /// The server closed the connection, or sent what isn't the protocol.
    ServerGone,
    /// A signal asked the client to end.
    #[cfg_attr(windows, allow(dead_code))]
    Signal(libc::c_int),
}

impl End {
    /// Whether the server should be told the client is leaving: it is
    /// gone already in the other cases, or told the client to go.
    fn detaches(&self) -> bool {
        matches!(self, End::StdinClosed | End::TerminalGone | End::Signal(_))
    }
}

/// Sends a message, one frame in one write, so frames from the threads that
/// share the connection never interleave.
fn send<W: Write>(sock: &Mutex<W>, msg: &ClientMsg) -> io::Result<()> {
    let mut sock = sock.lock().unwrap_or_else(|e| e.into_inner());
    sock.write_all(&proto::encode_client(msg))
}

/// Reads what is typed and sends it as `Input`, until the input ends.
#[cfg(unix)]
fn pump_input<R: Read, W: Write>(mut input: R, sock: &Mutex<W>) -> End {
    let mut buf = vec![0u8; READ_SIZE];
    loop {
        match input.read(&mut buf) {
            Ok(0) => return End::StdinClosed,
            Ok(n) => {
                if send(sock, &ClientMsg::Input(buf[..n].to_vec())).is_err() {
                    return End::ServerGone;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return End::StdinClosed,
        }
    }
}

/// Reads the server's messages and writes its output with `write`, until it
/// says to end or goes away.
fn pump_output<R: Read>(mut sock: R, mut write: impl FnMut(&[u8]) -> io::Result<()>) -> End {
    loop {
        match proto::read_server(&mut sock) {
            Ok(Some(ServerMsg::Output(bytes))) => {
                if write(&bytes).is_err() {
                    return End::TerminalGone;
                }
            }
            Ok(Some(ServerMsg::Exit { message })) => return End::Exit(message),
            // A command's reply means nothing to an attached terminal.
            Ok(Some(ServerMsg::Reply { .. })) => {}
            Ok(None) | Err(_) => return End::ServerGone,
        }
    }
}

/// Whether a server answers on the socket `SWITCHBOARD` names, unless
/// `SWITCHBOARD_NESTED` is `1`.
fn inside_switchboard(socket: Option<&std::ffi::OsStr>, nested: Option<&std::ffi::OsStr>) -> bool {
    if nested.is_some_and(|n| n == "1") {
        return false;
    }
    match socket {
        Some(path) if !path.is_empty() => UnixStream::connect(path).is_ok(),
        _ => false,
    }
}

/// The variable `switchboard try --print` exports when run in a pane,
/// whose own `SWITCHBOARD_PANE` it unsets, so the try's client still says
/// it is inside a workspace (`SWITCHBOARD_NESTED` being the one that lets
/// it attach there).
pub const IN_PANE: &str = "SWITCHBOARD_IN_PANE";

/// What a terminal says it is as it attaches, which src/mux/graphics.rs
/// decides by: its `TERM` and `TERM_PROGRAM` both, since Ghostty run with
/// `TERM=xterm-256color` names itself only in the second, its `COLORTERM`,
/// which says whether it draws truecolor, and `WindowsTerminal` where
/// `WT_SESSION` is set, since Windows Terminal says nothing of itself in
/// the others, and `local` where none of `SSH_CONNECTION`, `SSH_TTY`,
/// `SWITCHBOARD_PANE`, `IN_PANE`, `TMUX` and `STY` is, whose terminal can
/// read this computer's shared memory, which one over SSH, in a pane or
/// another multiplexer, or a client too old to say, can't (`var` reads a
/// variable).
pub fn attaching_as(var: impl Fn(&str) -> Option<String>) -> String {
    let get = |name: &str| var(name).unwrap_or_default();
    let windows_terminal = if get("WT_SESSION").is_empty() {
        ""
    } else {
        super::graphics::WINDOWS_TERMINAL
    };
    // Not in a pane (a workspace attached inside another's, as `switchboard
    // try` in a tab), nor under another multiplexer, whose terminal may
    // never see the commands.
    let local = [
        "SSH_CONNECTION",
        "SSH_TTY",
        "SWITCHBOARD_PANE",
        IN_PANE,
        "TMUX",
        "STY",
    ]
    .iter()
    .all(|v| get(v).is_empty());
    let local = if local { super::graphics::LOCAL } else { "" };
    format!(
        "{} {} {} {} {}",
        get("TERM"),
        get("TERM_PROGRAM"),
        get("COLORTERM"),
        windows_terminal,
        local
    )
    .split_whitespace()
    .collect::<Vec<_>>()
    .join(" ")
}

#[cfg(all(test, unix))]
mod tests {
    use super::os::*;
    use super::*;
    use crate::mux::socket::testing::TempDir;

    #[test]
    fn a_terminal_says_what_it_is_windows_terminal_by_its_session() {
        let vars = |set: &'static [(&str, &str)]| {
            move |name: &str| {
                set.iter()
                    .find(|(n, _)| *n == name)
                    .map(|(_, v)| v.to_string())
            }
        };
        assert_eq!(
            attaching_as(vars(&[("TERM", "xterm-256color"), ("WT_SESSION", "1b2c")])),
            "xterm-256color WindowsTerminal local"
        );
        assert_eq!(
            attaching_as(vars(&[
                ("TERM", "xterm-256color"),
                ("TERM_PROGRAM", "ghostty"),
                ("COLORTERM", "truecolor"),
            ])),
            "xterm-256color ghostty truecolor local"
        );
        assert_eq!(
            attaching_as(vars(&[("TERM", "xterm-256color"), ("WT_SESSION", "")])),
            "xterm-256color local",
            "an empty session says nothing"
        );
        assert_eq!(
            attaching_as(vars(&[
                ("TERM", "xterm-ghostty"),
                ("SSH_TTY", "/dev/ttys004")
            ])),
            "xterm-ghostty",
            "over SSH it isn't local"
        );
        assert_eq!(
            attaching_as(vars(&[
                ("TERM", "xterm-ghostty"),
                ("SWITCHBOARD_PANE", "%3")
            ])),
            "xterm-ghostty",
            "nor in a pane"
        );
        assert_eq!(
            attaching_as(vars(&[("TERM", "xterm-ghostty"), (IN_PANE, "1")])),
            "xterm-ghostty",
            "nor a try run in one"
        );
        assert!(crate::mux::graphics::truecolor(&attaching_as(vars(&[(
            "WT_SESSION",
            "1b2c"
        )]))));
    }
    use std::fs::File;
    use std::io::Cursor;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::sync::atomic::Ordering;
    use std::sync::{Arc, MutexGuard};
    use std::time::{Duration, Instant};
    use switchboard_sys::net::UnixListener;

    /// The tests that attach a terminal share the one `ATTACHED`.
    static TERMINAL_LOCK: Mutex<()> = Mutex::new(());

    fn terminal_lock() -> MutexGuard<'static, ()> {
        TERMINAL_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A pseudo-terminal: the master end the test reads and types into, the
    /// slave end the client sees as its terminal.
    struct Pty {
        master: OwnedFd,
        slave: OwnedFd,
    }

    impl Pty {
        fn open() -> Pty {
            // SAFETY: the usual opening of a pty pair; ptsname's buffer is
            // read before anything else calls it, the terminal tests being
            // serialized.
            unsafe {
                let master = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY);
                assert!(master >= 0, "posix_openpt");
                let master = OwnedFd::from_raw_fd(master);
                assert_eq!(libc::grantpt(master.as_raw_fd()), 0);
                assert_eq!(libc::unlockpt(master.as_raw_fd()), 0);
                let name = std::ffi::CStr::from_ptr(libc::ptsname(master.as_raw_fd())).to_owned();
                let slave = libc::open(name.as_ptr(), libc::O_RDWR | libc::O_NOCTTY);
                assert!(slave >= 0, "open the pty's slave");
                Pty {
                    master,
                    slave: OwnedFd::from_raw_fd(slave),
                }
            }
        }

        fn set_size(&self, cols: u16, rows: u16) {
            let ws = libc::winsize {
                ws_row: rows,
                ws_col: cols,
                ws_xpixel: 0,
                ws_ypixel: 0,
            };
            assert_eq!(
                unsafe { libc::ioctl(self.slave.as_raw_fd(), libc::TIOCSWINSZ, &ws) },
                0
            );
        }

        fn settings(&self) -> libc::termios {
            let mut t: libc::termios = unsafe { std::mem::zeroed() };
            assert_eq!(
                unsafe { libc::tcgetattr(self.slave.as_raw_fd(), &mut t) },
                0
            );
            t
        }

        /// Types into the terminal.
        fn type_in(&self, bytes: &[u8]) {
            write_fd(self.master.as_raw_fd(), bytes).unwrap();
        }

        /// What the terminal was sent, read until it ends with `want` or a
        /// few seconds pass.
        fn read_until(&self, want: &[u8]) -> Vec<u8> {
            let mut got = Vec::new();
            let deadline = Instant::now() + Duration::from_secs(5);
            while !got.ends_with(want) && Instant::now() < deadline {
                let mut pfd = libc::pollfd {
                    fd: self.master.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                if unsafe { libc::poll(&mut pfd, 1, 100) } <= 0 {
                    continue;
                }
                let mut buf = [0u8; 1024];
                let n = unsafe {
                    libc::read(self.master.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len())
                };
                if n <= 0 {
                    break;
                }
                got.extend_from_slice(&buf[..n as usize]);
            }
            got
        }
    }

    fn cooked() -> libc::termios {
        let mut t: libc::termios = unsafe { std::mem::zeroed() };
        t.c_iflag = libc::ICRNL | libc::IXON | libc::BRKINT;
        t.c_oflag = libc::OPOST | libc::ONLCR;
        t.c_lflag = libc::ICANON | libc::ECHO | libc::ISIG | libc::IEXTEN;
        t.c_cflag = libc::CS7 | libc::PARENB | libc::CREAD;
        t.c_cc[libc::VMIN] = 0;
        t.c_cc[libc::VTIME] = 5;
        t
    }

    #[test]
    fn raw_mode_turns_off_what_the_terminal_does_itself() {
        let raw = raw_mode(&cooked());
        assert_eq!(raw.c_lflag & (libc::ICANON | libc::ECHO | libc::ISIG), 0);
        assert_eq!(raw.c_lflag & libc::IEXTEN, 0);
        assert_eq!(raw.c_iflag & (libc::ICRNL | libc::IXON | libc::BRKINT), 0);
        assert_eq!(raw.c_oflag & libc::OPOST, 0);
        assert_eq!(raw.c_cflag & libc::CSIZE, libc::CS8);
        assert_eq!(raw.c_cflag & libc::PARENB, 0);
        assert_eq!(raw.c_cflag & libc::CREAD, libc::CREAD, "still reads");
        assert_eq!(raw.c_cc[libc::VMIN], 1);
        assert_eq!(raw.c_cc[libc::VTIME], 0);
    }

    #[test]
    fn leaving_turns_off_everything_entering_turned_on() {
        let enter = String::from_utf8(ENTER.to_vec()).unwrap();
        let leave = String::from_utf8(LEAVE.to_vec()).unwrap();
        for mode in enter.split('\x1b').filter(|m| !m.is_empty()) {
            let off = format!("\x1b{}l", mode.strip_suffix('h').unwrap());
            assert!(leave.contains(&off), "{mode:?} is turned off");
        }
        assert!(leave.contains("\x1b[?1003l"), "every-motion mouse too");
        assert!(leave.contains("\x1b[?25h"), "the cursor shown");
        assert!(leave.ends_with("\x1b[?1049l"), "the normal screen last");
    }

    #[test]
    fn only_some_endings_tell_the_server() {
        assert!(End::StdinClosed.detaches());
        assert!(End::TerminalGone.detaches());
        assert!(End::Signal(libc::SIGTERM).detaches());
        assert!(!End::ServerGone.detaches());
        assert!(!End::Exit(None).detaches());
    }

    fn frames(bytes: &[u8]) -> Vec<ClientMsg> {
        let mut r = Cursor::new(bytes.to_vec());
        let mut out = Vec::new();
        while let Some(msg) = proto::read_client(&mut r).unwrap() {
            out.push(msg);
        }
        out
    }

    #[test]
    fn what_is_typed_is_sent_as_it_is_read() {
        let sock = Mutex::new(Vec::new());
        let end = pump_input(Cursor::new(b"ls\r\x1b[A".to_vec()), &sock);
        assert_eq!(end, End::StdinClosed);
        let sent = frames(&sock.into_inner().unwrap());
        assert_eq!(sent, vec![ClientMsg::Input(b"ls\r\x1b[A".to_vec())]);
    }

    #[test]
    fn typing_stops_when_the_server_is_gone() {
        struct Closed;
        impl Write for Closed {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::Error::from(io::ErrorKind::BrokenPipe))
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let end = pump_input(Cursor::new(b"x".to_vec()), &Mutex::new(Closed));
        assert_eq!(end, End::ServerGone);
    }

    #[test]
    fn output_is_written_until_the_server_says_to_end() {
        let mut stream = Vec::new();
        stream.extend(proto::encode_server(&ServerMsg::Output(b"one".to_vec())));
        stream.extend(proto::encode_server(&ServerMsg::Reply {
            code: 0,
            stdout: Vec::new(),
            stderr: Vec::new(),
        }));
        stream.extend(proto::encode_server(&ServerMsg::Output(b"two".to_vec())));
        stream.extend(proto::encode_server(&ServerMsg::Exit {
            message: Some("[detached]".into()),
        }));
        stream.extend(proto::encode_server(&ServerMsg::Output(b"never".to_vec())));
        let mut written = Vec::new();
        let end = pump_output(Cursor::new(stream), |b| {
            written.push(b.to_vec());
            Ok(())
        });
        assert_eq!(end, End::Exit(Some("[detached]".into())));
        assert_eq!(written, vec![b"one".to_vec(), b"two".to_vec()]);
    }

    #[test]
    fn output_ends_when_the_server_goes_or_the_terminal_does() {
        let stream = proto::encode_server(&ServerMsg::Output(b"x".to_vec()));
        let end = pump_output(Cursor::new(stream.clone()), |_| Ok(()));
        assert_eq!(end, End::ServerGone);

        let end = pump_output(Cursor::new(stream[..3].to_vec()), |_| Ok(()));
        assert_eq!(end, End::ServerGone, "a frame cut short");

        let end = pump_output(Cursor::new(stream), |_| {
            Err(io::Error::from(io::ErrorKind::BrokenPipe))
        });
        assert_eq!(end, End::TerminalGone);
    }

    #[test]
    fn resizes_are_sent_once_for_each_new_size() {
        let sizes = Mutex::new(vec![
            Size::cells(100, 30),
            Size::cells(100, 30),
            Size::cells(120, 40),
        ]);
        let measure = || sizes.lock().unwrap().remove(0);
        let winch = libc::SIGWINCH as u8;
        // Two resizes read together are one measurement; the second batch
        // finds the size unchanged; the third has a new one.
        let pipe = ChunkedReader(vec![vec![winch, winch], vec![winch], vec![winch]]);
        let sock = Mutex::new(Vec::new());
        assert_eq!(
            pump_signals(pipe, measure, &sock, Size::cells(80, 24)),
            None
        );
        let sent = frames(&sock.into_inner().unwrap());
        assert_eq!(
            sent,
            vec![
                ClientMsg::Resize {
                    cols: 100,
                    rows: 30,
                    xpixel: 0,
                    ypixel: 0
                },
                ClientMsg::Resize {
                    cols: 120,
                    rows: 40,
                    xpixel: 0,
                    ypixel: 0
                },
            ]
        );
    }

    #[test]
    fn a_signal_to_end_ends_the_attachment() {
        let pipe = ChunkedReader(vec![vec![libc::SIGWINCH as u8, libc::SIGTERM as u8]]);
        let sock = Mutex::new(Vec::new());
        let end = pump_signals(pipe, || Size::cells(80, 24), &sock, Size::cells(80, 24));
        assert_eq!(end, Some(End::Signal(libc::SIGTERM)));
        assert!(sock.into_inner().unwrap().is_empty());
    }

    /// A reader giving each of its chunks to one read, as a pipe gives
    /// what was written to it since the last read.
    struct ChunkedReader(Vec<Vec<u8>>);

    impl Read for ChunkedReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.0.is_empty() {
                return Ok(0);
            }
            let chunk = self.0.remove(0);
            buf[..chunk.len()].copy_from_slice(&chunk);
            Ok(chunk.len())
        }
    }

    #[test]
    fn a_pane_of_a_running_server_is_inside_switchboard() {
        let tmp = TempDir::new();
        let sock = tmp.path().join("sock");
        let path = sock.as_os_str();
        assert!(!inside_switchboard(Some(path), None), "nothing listens yet");
        let _listener = UnixListener::bind(&sock).unwrap();
        assert!(inside_switchboard(Some(path), None));
        assert!(inside_switchboard(Some(path), Some("0".as_ref())));
        assert!(!inside_switchboard(Some(path), Some("1".as_ref())));
        assert!(!inside_switchboard(None, None));
        assert!(!inside_switchboard(Some("".as_ref()), None));
    }

    #[test]
    fn a_size_is_read_from_a_terminal_and_assumed_otherwise() {
        let pty = Pty::open();
        pty.set_size(132, 43);
        assert_eq!(window_size(pty.slave.as_raw_fd()), (132, 43));
        pty.set_size(0, 0);
        assert_eq!(window_size(pty.slave.as_raw_fd()), DEFAULT_SIZE);

        let mut fds = [0; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        assert_eq!(window_size(fds[0]), DEFAULT_SIZE);
        unsafe {
            libc::close(fds[0]);
            libc::close(fds[1]);
        }
    }

    #[test]
    fn the_terminal_is_raw_while_attached_and_put_back_after() {
        let _lock = terminal_lock();
        let pty = Pty::open();
        let before = pty.settings();
        assert_ne!(before.c_lflag & libc::ICANON, 0, "a new pty is cooked");
        let fd = pty.slave.as_raw_fd();

        let terminal = Terminal::enter(fd, fd, false).unwrap();
        assert_eq!(pty.read_until(ENTER), ENTER);
        let raw = pty.settings();
        assert_eq!(raw.c_lflag & (libc::ICANON | libc::ECHO | libc::ISIG), 0);

        write_screen(b"drawn").unwrap();
        assert_eq!(pty.read_until(b"drawn"), b"drawn");

        drop(terminal);
        assert_eq!(pty.read_until(LEAVE), LEAVE);
        let after = pty.settings();
        // PENDIN aside, which macOS's kernel sets itself as a terminal goes
        // back to canonical mode, to have the input pending typed again.
        assert_eq!(
            after.c_lflag & !libc::PENDIN,
            before.c_lflag & !libc::PENDIN
        );
        assert_eq!(after.c_iflag, before.c_iflag);
        assert_eq!(after.c_oflag, before.c_oflag);
        assert!(write_screen(b"late").is_err(), "nothing after it is back");
        // Putting it back again does nothing.
        restore_terminal();
    }

    #[test]
    fn extended_keys_are_asked_for_on_the_alternate_screen_and_taken_back_there() {
        let _lock = terminal_lock();
        let pty = Pty::open();
        let fd = pty.slave.as_raw_fd();
        let terminal = Terminal::enter(fd, fd, true).unwrap();
        let on = [ENTER, KEYS_ON].concat();
        assert_eq!(pty.read_until(&on), on);
        drop(terminal);
        let off = [KEYS_OFF, LEAVE].concat();
        assert_eq!(pty.read_until(&off), off);
    }

    #[test]
    fn the_pointer_is_put_back_where_the_terminal_takes_osc_22() {
        let _lock = terminal_lock();
        let pty = Pty::open();
        let fd = pty.slave.as_raw_fd();
        POINTER.store(true, Ordering::Relaxed);
        let terminal = Terminal::enter(fd, fd, false).unwrap();
        pty.read_until(ENTER);
        drop(terminal);
        POINTER.store(false, Ordering::Relaxed);
        let off = [LEAVE, b"\x1b]22;text\x1b\\"].concat();
        assert_eq!(pty.read_until(&off), off);
    }

    #[test]
    fn a_terminal_that_is_not_one_is_refused() {
        let _lock = terminal_lock();
        let tmp = TempDir::new();
        let file = File::create(tmp.path().join("not-a-tty")).unwrap();
        assert!(Terminal::enter(file.as_raw_fd(), file.as_raw_fd(), false).is_err());
        assert!(ATTACHED.lock().unwrap().is_none());
    }

    /// The server's end of an attachment, for the tests that run one.
    struct FakeServer(UnixStream);

    impl FakeServer {
        fn next(&mut self) -> Option<ClientMsg> {
            proto::read_client(&mut self.0).unwrap()
        }

        fn send(&mut self, msg: &ServerMsg) {
            self.0.write_all(&proto::encode_server(msg)).unwrap();
        }

        /// The typed bytes, gathered over as many `Input` frames as they
        /// arrive in.
        fn typed(&mut self, len: usize) -> Vec<u8> {
            let mut got = Vec::new();
            while got.len() < len {
                match self.next() {
                    Some(ClientMsg::Input(bytes)) => got.extend(bytes),
                    other => panic!("expected input, got {other:?}"),
                }
            }
            got
        }
    }

    fn hello() -> ClientMsg {
        ClientMsg::Attach {
            session: Some("main".into()),
            cols: 80,
            rows: 24,
            term: "xterm-256color".into(),
            xpixel: 0,
            ypixel: 0,
            cwd: None,
        }
    }

    #[test]
    fn an_attachment_carries_keys_screens_and_resizes() {
        let _lock = terminal_lock();
        let pty = Pty::open();
        let fd = pty.slave.as_raw_fd();
        let terminal = Terminal::enter(fd, fd, false).unwrap();
        pty.read_until(ENTER);

        let (client, server) = UnixStream::pair().unwrap();
        let mut server = FakeServer(server);
        let (signal_read, signal_write) = signal_pipe().unwrap();
        let size = Arc::new(Mutex::new(Size::cells(80, 24)));
        let measured = Arc::clone(&size);
        let running = std::thread::spawn(move || {
            run(
                client,
                fd,
                hello(),
                File::from(signal_read),
                Size::cells(80, 24),
                move || *measured.lock().unwrap(),
            )
        });

        assert_eq!(server.next(), Some(hello()));
        pty.type_in(b"echo hi\r");
        assert_eq!(server.typed(8), b"echo hi\r");

        server.send(&ServerMsg::Output(b"\x1b[Hscreen".to_vec()));
        assert_eq!(pty.read_until(b"screen"), b"\x1b[Hscreen");

        // The window's pixels go with its size, for the cell's.
        *size.lock().unwrap() = Size {
            cols: 100,
            rows: 50,
            xpixel: 1600,
            ypixel: 1700,
        };
        write_fd(signal_write.as_raw_fd(), &[libc::SIGWINCH as u8]).unwrap();
        assert_eq!(
            server.next(),
            Some(ClientMsg::Resize {
                cols: 100,
                rows: 50,
                xpixel: 1600,
                ypixel: 1700
            })
        );

        server.send(&ServerMsg::Exit {
            message: Some("[exited]".into()),
        });
        assert_eq!(running.join().unwrap(), End::Exit(Some("[exited]".into())));
        drop(terminal);
        assert!(pty.read_until(LEAVE).ends_with(LEAVE));
        // The client hung up; it said nothing more.
        assert_eq!(server.next(), None);
        drop(signal_write);
    }

    #[test]
    fn an_attachment_ended_by_a_signal_detaches() {
        let _lock = terminal_lock();
        let pty = Pty::open();
        let fd = pty.slave.as_raw_fd();
        let terminal = Terminal::enter(fd, fd, false).unwrap();

        let (client, server) = UnixStream::pair().unwrap();
        let mut server = FakeServer(server);
        let (signal_read, signal_write) = signal_pipe().unwrap();
        let running = std::thread::spawn(move || {
            run(
                client,
                fd,
                hello(),
                File::from(signal_read),
                Size::cells(80, 24),
                || Size::cells(80, 24),
            )
        });
        assert_eq!(server.next(), Some(hello()));
        write_fd(signal_write.as_raw_fd(), &[libc::SIGHUP as u8]).unwrap();
        assert_eq!(running.join().unwrap(), End::Signal(libc::SIGHUP));
        assert_eq!(server.next(), Some(ClientMsg::Detach));
        assert_eq!(server.next(), None);
        drop(terminal);
    }

    #[test]
    fn an_attachment_ends_when_the_server_goes() {
        let _lock = terminal_lock();
        let pty = Pty::open();
        let fd = pty.slave.as_raw_fd();
        let terminal = Terminal::enter(fd, fd, false).unwrap();

        let (client, server) = UnixStream::pair().unwrap();
        let mut server = FakeServer(server);
        let (signal_read, _signal_write) = signal_pipe().unwrap();
        let running = std::thread::spawn(move || {
            run(
                client,
                fd,
                hello(),
                File::from(signal_read),
                Size::cells(80, 24),
                || Size::cells(80, 24),
            )
        });
        assert_eq!(server.next(), Some(hello()));
        drop(server);
        assert_eq!(running.join().unwrap(), End::ServerGone);
        drop(terminal);
    }

    #[test]
    fn a_signal_reaches_the_pipe() {
        let _lock = terminal_lock();
        let (signals, mut pipe) = Signals::install().unwrap();
        // SAFETY: raising SIGWINCH, which the handler just installed takes;
        // its default is to be ignored, so nothing else in the tests
        // minds it.
        assert_eq!(unsafe { libc::raise(libc::SIGWINCH) }, 0);
        let mut byte = [0u8; 1];
        pipe.read_exact(&mut byte).unwrap();
        assert_eq!(byte[0] as libc::c_int, libc::SIGWINCH);
        drop(signals);
        // The pipe is closed once the handlers are put back.
        assert_eq!(pipe.read(&mut byte).unwrap(), 0);
        assert_eq!(SIGNAL_FD.load(Ordering::SeqCst), -1);
    }

    #[test]
    fn writes_wait_out_a_full_non_blocking_descriptor() {
        let (read, write) = signal_pipe().unwrap();
        // The writing end is non-blocking; a write larger than the pipe
        // holds has to wait for the reader rather than fail.
        let reader = std::thread::spawn(move || {
            let mut file = File::from(read);
            let mut all = Vec::new();
            file.read_to_end(&mut all).unwrap();
            all.len()
        });
        let big = vec![b'x'; 1 << 20];
        write_fd(write.as_raw_fd(), &big).unwrap();
        drop(write);
        assert_eq!(reader.join().unwrap(), 1 << 20);
    }
}

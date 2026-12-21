//! The attached terminal on Windows (src/mux/client.rs): its console made
//! raw, what is typed read from it as a terminal's bytes, and its size,
//! which the console tells as it changes and is looked at a few times a
//! second besides, since not every terminal says so. No signal is involved:
//! Ctrl-C is a key like any other in a raw console, and a window closed ends
//! this process, which the server sees as its connection closing.

use std::io::{self, IsTerminal, Write};
use std::net::Shutdown;
use std::process::ExitCode;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, Once, mpsc};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use switchboard_sys::console::{Console, Got, Saved};
use switchboard_sys::net::UnixStream;

use super::*;
use crate::settings::Key;

/// How often the size is looked at while nothing is typed.
const LOOK: Duration = Duration::from_millis(250);

/// The console attached, and how it was.
struct Attached {
    console: Console,
    saved: Saved,
    /// Whether `KEYS_ON` was asked, so `KEYS_OFF` takes it back.
    keys: bool,
}

static ATTACHED: Mutex<Option<Attached>> = Mutex::new(None);

static PANIC_HOOK: Once = Once::new();

/// Attaches this terminal to `session` (the server's default when `None`),
/// starting the server when none runs, until the server says to end.
///
/// Inside a Switchboard pane (`SWITCHBOARD` names a server that answers) it
/// refuses, since a workspace drawn inside its own pane feeds on itself;
/// `SWITCHBOARD_NESTED=1` attaches anyway. The server going away is an
/// error.
pub fn attach(session: Option<String>) -> Result<ExitCode> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        bail!("switchboard needs a terminal");
    }
    if inside_switchboard(
        std::env::var_os("SWITCHBOARD").as_deref(),
        std::env::var_os("SWITCHBOARD_NESTED").as_deref(),
    ) {
        bail!("already inside Switchboard");
    }
    let stream = socket::connect_or_start()?;
    let console = Console::open().context("couldn't open the terminal")?;
    let size = measure(&console);
    let term = attaching_as(|name| std::env::var(name).ok());
    let keys = crate::settings::is_on(Key::EXTENDED_KEYS);
    POINTER.store(
        crate::mux::graphics::pointer_shapes(&term),
        Ordering::Relaxed,
    );
    let input = console.try_clone().context("couldn't open the terminal")?;
    let terminal = Terminal::enter(console, keys).context("couldn't set up the terminal")?;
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
    let end = run(stream, input, &hello, size);
    drop(terminal);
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
/// sends `hello`, then what is typed and each change of size on one thread,
/// and writes the server's output to the terminal on another.
fn run(stream: UnixStream, input: Console, hello: &ClientMsg, size: Size) -> End {
    let (Ok(writer), Ok(reader)) = (stream.try_clone(), stream.try_clone()) else {
        return End::ServerGone;
    };
    let writer = Arc::new(Mutex::new(writer));
    if send(&writer, hello).is_err() {
        return End::ServerGone;
    }
    let (tx, rx) = mpsc::channel();
    let (to_server, done) = (Arc::clone(&writer), tx.clone());
    std::thread::spawn(move || {
        let _ = done.send(pump_console(input, &to_server, size));
    });
    std::thread::spawn(move || {
        let _ = tx.send(pump_output(reader, write_screen));
    });
    let end = rx.recv().unwrap_or(End::ServerGone);
    if end.detaches() {
        let _ = send(&writer, &ClientMsg::Detach);
    }
    // Ends the output thread; the input thread goes with the process.
    let _ = stream.shutdown(Shutdown::Both);
    end
}

/// Sends what is typed, and the size whenever it is other than the last
/// one sent.
fn pump_console<W: Write>(mut console: Console, sock: &Mutex<W>, mut last: Size) -> End {
    loop {
        let typed = match console.read(Some(LOOK)) {
            Ok(Got::Bytes(bytes)) => bytes,
            Ok(Got::Resized | Got::Nothing) => Vec::new(),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return End::StdinClosed,
        };
        let now = measure(&console);
        if now != last {
            let resize = ClientMsg::Resize {
                cols: now.cols,
                rows: now.rows,
                xpixel: now.xpixel,
                ypixel: now.ypixel,
            };
            if send(sock, &resize).is_err() {
                return End::ServerGone;
            }
            last = now;
        }
        if !typed.is_empty() && send(sock, &ClientMsg::Input(typed)).is_err() {
            return End::ServerGone;
        }
    }
}

/// The window's size in cells, the usual 80 by 24 when it won't say; a
/// console tells nothing of its pixels.
fn measure(console: &Console) -> Size {
    let (cols, rows) = console.size().unwrap_or(DEFAULT_SIZE);
    Size {
        cols,
        rows,
        xpixel: 0,
        ypixel: 0,
    }
}

/// The terminal set up for attaching; dropping it puts it back.
struct Terminal;

impl Terminal {
    /// Makes the console raw and turns the modes in `ENTER` on, and with
    /// `keys` asks for `KEYS_ON`. Any failure on the way puts back what was
    /// done.
    fn enter(console: Console, keys: bool) -> io::Result<Terminal> {
        PANIC_HOOK.call_once(|| {
            let previous = std::panic::take_hook();
            std::panic::set_hook(Box::new(move |info| {
                restore_terminal();
                previous(info);
            }));
            // Ctrl-Break, which no console takes as a key.
            switchboard_sys::process::on_end(true, |signal| {
                restore_terminal();
                switchboard_sys::process::end_as(signal);
            });
        });
        let saved = console.raw()?;
        *ATTACHED.lock().unwrap_or_else(|e| e.into_inner()) = Some(Attached {
            console,
            saved,
            keys,
        });
        let terminal = Terminal;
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
/// the console's settings as they were. Nothing is written to it after.
fn restore_terminal() {
    let mut attached = ATTACHED.lock().unwrap_or_else(|e| e.into_inner());
    let Some(term) = attached.take() else {
        return;
    };
    if term.keys {
        let _ = term.console.write(KEYS_OFF);
    }
    let _ = term.console.write(LEAVE);
    if POINTER.load(Ordering::Relaxed) {
        let _ = term.console.write(&crate::ui::pointer::Pointer::Text.osc());
    }
    term.console.restore(&term.saved);
}

/// Writes to the attached terminal, all of it before returning; an error once
/// the terminal has been put back.
fn write_screen(bytes: &[u8]) -> io::Result<()> {
    let attached = ATTACHED.lock().unwrap_or_else(|e| e.into_inner());
    match attached.as_ref() {
        Some(term) => term.console.write(bytes),
        None => Err(io::Error::new(
            io::ErrorKind::BrokenPipe,
            "the terminal has been put back",
        )),
    }
}

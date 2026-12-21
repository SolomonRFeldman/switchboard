//! A pane's terminal on Windows (src/mux/pty.rs is Unix's): a
//! pseudo-console, the program running in it, and three threads, one
//! reading what the program writes, one writing what is typed to it and one
//! waiting for it to end.
//!
//! The pseudo-console is Windows Terminal's own (`conpty.dll`, with the
//! `OpenConsole.exe` it starts) when they are beside the binary, else
//! Windows' built-in one, as portable-pty finds them. The built-in one draws
//! the program's output into a screen of its own and sends only what
//! changed, which can drift from the pane's and leave pieces of old lines.
//!
//! A pseudo-console stays open once its program has ended, where a Unix
//! terminal closes with its last program, so the thread waiting on the
//! program closes it, which has it write what it still holds and then end
//! the reader. Closing it is also how a pane's program is hung up: Windows
//! tells everything in it that its console is closing, and ends what is left
//! a few seconds after.
//!
//! Nothing here can be handed to another process as Unix hands a
//! descriptor over, so `switchboard upgrade` can't keep the panes on
//! Windows (src/mux/upgrade.rs says so when asked).

use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::{Context, Result};
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use tokio::sync::mpsc::UnboundedSender;

use super::{PaneEvent, PaneId};

/// Bytes read from the pseudo-console at a time.
const READ_SIZE: usize = 64 * 1024;
/// How long a program told its console is closing has to end before it is
/// ended, a little past the five seconds Windows gives it.
const CLOSING: Duration = Duration::from_secs(6);

/// The programs still waited on, as on Unix.
static WAITING: AtomicUsize = AtomicUsize::new(0);

/// How many programs this process still waits on, its panes' and those of
/// panes closed but not yet ended.
pub fn programs_running() -> usize {
    WAITING.load(Ordering::SeqCst)
}

/// A pseudo-console just opened and the program started in it.
pub struct Master {
    console: Box<dyn MasterPty + Send>,
    child: Box<dyn Child + Send + Sync>,
}

/// Opens a pseudo-console of `size` and starts `cmd` in it.
pub fn open(cmd: CommandBuilder, size: PtySize) -> Result<(Master, Option<u32>)> {
    let pair = native_pty_system()
        .openpty(size)
        .context("opening a terminal for the pane")?;
    let child = pair
        .slave
        .spawn_command(cmd)
        .context("starting the pane's program")?;
    let pid = child.process_id();
    // The other end holds the same pseudo-console, which closes only once
    // both are let go of.
    drop(pair.slave);
    let console = pair.master;
    Ok((Master { console, child }, pid))
}

/// Windows sets no limit on what a process may open worth raising.
pub fn raise_open_files_limit() {}

/// A pane's terminal: its pseudo-console, its program, and its threads.
pub struct Pty {
    shared: Arc<Shared>,
    input: Sender<Vec<u8>>,
    pid: Option<u32>,
}

/// What the pane and its threads share.
struct Shared {
    /// `None` once it is closed.
    console: Mutex<Option<Box<dyn MasterPty + Send>>>,
    /// Set once the program has ended, after which its pid may be another
    /// process's.
    ended: AtomicBool,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Shared {
    /// Closes the pseudo-console, off the caller's thread: closing it can
    /// wait until everything in it has ended.
    fn close(&self) {
        if let Some(console) = lock(&self.console).take() {
            let closing = std::thread::Builder::new()
                .name("pane closing".into())
                .spawn(move || drop(console));
            if let Err(e) = closing {
                eprintln!("switchboard server: closing a pane's terminal: {e}");
            }
        }
    }
}

impl Pty {
    /// Starts the threads of a terminal just opened: what the program
    /// writes and its end go to `events` as pane `id`'s program
    /// `generation`. The program is ended if this fails.
    pub fn spawned(
        master: Master,
        pid: Option<u32>,
        id: PaneId,
        generation: u64,
        events: UnboundedSender<PaneEvent>,
    ) -> Result<Pty> {
        let Master { console, mut child } = master;
        let threads = (|| {
            let reader = console.try_clone_reader()?;
            let writer = console.take_writer()?;
            let (input, typed) = channel::<Vec<u8>>();
            std::thread::Builder::new()
                .name(format!("pane {id} writer"))
                .spawn(move || write_loop(writer, &typed))?;
            let output = events.clone();
            let reading = std::thread::Builder::new()
                .name(format!("pane {id} reader"))
                .spawn(move || read_loop(reader, id, generation, &output))?;
            anyhow::Ok((input, reading))
        })();
        let (input, reading) = match threads {
            Ok(started) => started,
            Err(e) => {
                let _ = child.kill();
                return Err(e);
            }
        };
        let shared = Arc::new(Shared {
            console: Mutex::new(Some(console)),
            ended: AtomicBool::new(false),
        });
        let waiting = shared.clone();
        WAITING.fetch_add(1, Ordering::SeqCst);
        let started = std::thread::Builder::new()
            .name(format!("pane {id} program"))
            .spawn(move || {
                let code = child.wait().ok().map(|s| s.exit_code() as i32);
                waiting.ended.store(true, Ordering::Release);
                waiting.close();
                // What it wrote last is read before its end is told.
                let _ = reading.join();
                let _ = events.send(PaneEvent::Exited(id, generation, code));
                WAITING.fetch_sub(1, Ordering::SeqCst);
            });
        if let Err(e) = started {
            WAITING.fetch_sub(1, Ordering::SeqCst);
            shared.close();
            return Err(e.into());
        }
        Ok(Pty { shared, input, pid })
    }

    /// The program's pid.
    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    /// Whether the program has ended (its pid may be another's now).
    pub fn reaped(&self) -> bool {
        self.shared.ended.load(Ordering::Acquire)
    }

    /// Queues bytes for the program; it fails once the program has ended.
    pub fn write(&self, bytes: &[u8]) -> std::io::Result<()> {
        let gone = || {
            std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "the pane's program has ended",
            )
        };
        if self.reaped() {
            return Err(gone());
        }
        if bytes.is_empty() {
            return Ok(());
        }
        self.input.send(bytes.to_vec()).map_err(|_| gone())
    }

    /// Gives the terminal its size, which the program learns of when it
    /// changed.
    pub fn resize(&self, size: PtySize) -> std::io::Result<()> {
        match lock(&self.shared.console).as_ref() {
            Some(console) => console.resize(size).map_err(std::io::Error::other),
            None => Ok(()),
        }
    }

    /// The process in front in the terminal: Windows keeps no such thing,
    /// so it is read from what the pane's program has started
    /// (`procinfo::front_of`).
    pub fn foreground_pgid(&self) -> Option<u32> {
        if self.reaped() {
            return None;
        }
        self.pid.map(super::procinfo::front_of)
    }

    /// Hangs the program up, as closing its window does. What hasn't ended
    /// by itself once Windows' own wait is over is ended.
    pub fn hang_up(&self) {
        if self.reaped() {
            return;
        }
        self.shared.close();
        let (shared, pid) = (self.shared.clone(), self.pid);
        let _ = std::thread::Builder::new()
            .name("pane hangup".into())
            .spawn(move || {
                std::thread::sleep(CLOSING);
                if let Some(pid) = pid.filter(|_| !shared.ended.load(Ordering::Acquire)) {
                    switchboard_sys::process::kill_group(pid.into());
                }
            });
    }
}

/// Reads the program's output until the pseudo-console closes, reading on
/// once the server has stopped listening so the program never waits on it.
fn read_loop(
    mut reader: Box<dyn Read + Send>,
    id: PaneId,
    generation: u64,
    events: &UnboundedSender<PaneEvent>,
) {
    let mut buf = vec![0u8; READ_SIZE];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => return,
            Ok(n) => {
                let _ = events.send(PaneEvent::Output(id, generation, buf[..n].to_vec()));
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return,
        }
    }
}

/// Writes what the server queued for the program, in order, until the pane
/// is let go of or the pseudo-console closes.
fn write_loop(mut writer: Box<dyn Write + Send>, typed: &std::sync::mpsc::Receiver<Vec<u8>>) {
    while let Ok(bytes) = typed.recv() {
        if writer
            .write_all(&bytes)
            .and_then(|()| writer.flush())
            .is_err()
        {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;
    use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

    const SIZE: PtySize = PtySize {
        rows: 10,
        cols: 60,
        pixel_width: 0,
        pixel_height: 0,
    };

    fn start(id: u32, argv: &[&str]) -> (Pty, UnboundedReceiver<PaneEvent>) {
        let mut cmd = CommandBuilder::from_argv(argv.iter().map(Into::into).collect());
        cmd.cwd(std::env::temp_dir());
        let (master, pid) = open(cmd, SIZE).unwrap();
        let (tx, rx) = unbounded_channel();
        (Pty::spawned(master, pid, PaneId(id), 1, tx).unwrap(), rx)
    }

    /// What the program writes until `done` holds of it, answering the
    /// pseudo-console's question of where the cursor is as a pane's emulator
    /// does; the exit, if it came first.
    fn read_until(
        pty: &Pty,
        rx: &mut UnboundedReceiver<PaneEvent>,
        seen: &mut String,
        done: impl Fn(&str) -> bool,
    ) -> Option<Option<i32>> {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            match rx.try_recv() {
                Ok(PaneEvent::Output(_, _, bytes)) => {
                    let text = String::from_utf8_lossy(&bytes);
                    if text.contains("\x1b[6n") {
                        let _ = pty.write(b"\x1b[1;1R");
                    }
                    seen.push_str(&text);
                }
                Ok(PaneEvent::Exited(_, _, code)) => return Some(code),
                Err(_) if done(seen) => return None,
                Err(_) => {
                    assert!(Instant::now() < deadline, "timed out; read {seen:?}");
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        }
    }

    #[test]
    fn a_program_is_read_written_and_waited_for() {
        let (pty, mut rx) = start(
            1,
            &["cmd", "/v:on", "/c", "set /p x= & echo got:!x!& exit 4"],
        );
        let mut seen = String::new();
        pty.write(b"hello\r").unwrap();
        // It may end before what it wrote is looked at.
        let mut end = read_until(&pty, &mut rx, &mut seen, |s| s.contains("got:hello"));
        assert!(seen.contains("got:hello"), "{seen:?}");
        while end.is_none() {
            end = read_until(&pty, &mut rx, &mut seen, |_| false);
        }
        assert_eq!(end, Some(Some(4)), "{seen:?}");
        assert!(pty.write(b"x").is_err(), "nothing is written after the end");
    }

    #[test]
    fn a_program_hung_up_ends_with_what_it_started() {
        let (pty, mut rx) = start(2, &["cmd", "/k", "ping -n 60 127.0.0.1"]);
        let mut seen = String::new();
        read_until(&pty, &mut rx, &mut seen, |s| s.contains("127.0.0.1"));
        // The list of processes is kept for a moment, so it may be behind.
        let deadline = Instant::now() + Duration::from_secs(10);
        let front = loop {
            match pty.foreground_pgid() {
                Some(front) if Some(front) != pty.pid() => break front,
                _ => assert!(Instant::now() < deadline, "the shell stays in front"),
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        pty.hang_up();
        while read_until(&pty, &mut rx, &mut seen, |_| false).is_none() {}
        let deadline = Instant::now() + Duration::from_secs(10);
        while switchboard_sys::process::is_alive(front.into()) {
            assert!(Instant::now() < deadline, "still running");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn a_missing_program_says_why_it_failed() {
        let cmd = CommandBuilder::from_argv(vec!["C:/nonexistent/switchboard-missing.exe".into()]);
        let Err(e) = open(cmd, SIZE) else {
            panic!("a missing program started");
        };
        let said = format!("{e:#}");
        assert!(said.len() > "starting the pane's program: ".len(), "{said}");
    }
}

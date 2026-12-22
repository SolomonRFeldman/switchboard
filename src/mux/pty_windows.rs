//! A pane's terminal on Windows as the server holds it (src/mux/pty.rs is
//! Unix's): the two pipes to its keeper (src/mux/keeper.rs), the process
//! that has the pseudo-console and the program in it, and two threads, one
//! reading what the keeper says and one writing to it. The pipes can be
//! handed to a new build as Unix's descriptor is, so the program goes on
//! through `switchboard upgrade` (src/mux/upgrade.rs).
//!
//! The pseudo-console is Windows Terminal's own (`conpty.dll`, with the
//! `OpenConsole.exe` it starts) when they are beside the binary, else
//! Windows' built-in one, as portable-pty finds them. The built-in one draws
//! the program's output into a screen of its own and sends only what
//! changed, which can drift from the pane's and leave pieces of old lines.
//!
//! A pseudo-console stays open once its program has ended, where a Unix
//! terminal closes with its last program, so the keeper closes it then,
//! which has it write what it still holds. Closing it is also how a pane's
//! program is hung up: Windows tells everything in it that its console is
//! closing, and the keeper ends what is left a few seconds after.
//!
//! Paused, the keeper sends nothing once it has said so, and the reader
//! waits here; what is typed meanwhile is kept for whoever resumes, this
//! server or the build it hands the pipes to.

use std::io::{BufReader, PipeReader, PipeWriter, Write};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

use anyhow::{Context, Result, bail};
use portable_pty::{CommandBuilder, PtySize};
use switchboard_sys::handles::{self, Numbered};
use tokio::sync::mpsc::UnboundedSender;

use super::keeper::{self, Kind, frame};
use super::pane::HandedPane;
use super::{PaneEvent, PaneId};

/// The programs still waited on, as on Unix.
static WAITING: AtomicUsize = AtomicUsize::new(0);

/// How many programs this process still waits on, its panes' and those of
/// panes closed but not yet ended.
pub fn programs_running() -> usize {
    WAITING.load(Ordering::SeqCst)
}

/// The pipes to a pane's keeper.
#[derive(Debug)]
pub struct Master {
    /// What the keeper says.
    output: PipeReader,
    /// What it is told.
    input: PipeWriter,
}

/// Starts a keeper and has it start `cmd` in a pseudo-console of `size`,
/// giving the program's pid.
pub fn open(cmd: CommandBuilder, size: PtySize) -> Result<(Master, Option<u32>)> {
    let (mut output, mut input) = keeper::launch()?;
    let start = keeper::start_bytes(&cmd, size)?;
    let gone = "the pane's keeper ended as it started";
    input.write_all(&frame(Kind::Start, &start)).context(gone)?;
    // Read with no buffer, so what comes after it waits for the reader.
    let (kind, bytes) = keeper::read_frame(&mut output).context(gone)?;
    if kind != Kind::Started as u8 {
        bail!("{}", String::from_utf8_lossy(&bytes));
    }
    let pid = bytes.try_into().ok().map(u32::from_le_bytes);
    Ok((Master { output, input }, pid.filter(|p| *p != 0)))
}

/// Windows sets no limit on what a process may open worth raising.
pub fn raise_open_files_limit() {}

/// Whether a handle is open in this process.
pub fn is_open(number: i32) -> bool {
    handles::is_open(number)
}

/// Whether the programs started from here on are kept from a handle, by
/// Unix's name for it: cleared on the ones handed to a new build.
pub fn set_cloexec(number: i32, on: bool) -> std::io::Result<()> {
    handles::set_inherited(number, !on)
}

/// Nothing to do: only a handle marked for it is ever inherited.
pub fn close_on_exec_all_but(_keep: &[i32]) {}

/// Keeps every handle handed over from what this build starts, before it
/// starts anything. Nothing else came with them.
pub fn close_all_but(keep: &[i32]) {
    for number in keep {
        let _ = set_cloexec(*number, true);
    }
}

/// The terminal of a pane handed over, through copies of its handles, so
/// one that can't be taken up is left open and its program goes on.
pub fn handed(pane: &HandedPane) -> Result<Master> {
    let copy = |number: i32| {
        if !is_open(number) {
            bail!("its terminal's handle {number} isn't open");
        }
        handles::duplicate(number).context("copying its terminal's handle")
    };
    Ok(Master {
        output: copy(pane.fd)?.into(),
        input: copy(pane.fd_input.unwrap_or(0))?.into(),
    })
}

/// Closes the handles handed over, once the pane holds its copies.
pub fn taken(pane: &HandedPane) {
    for number in [Some(pane.fd), pane.fd_input].into_iter().flatten() {
        // SAFETY: handed over open (`handed`), and owned by nothing else.
        unsafe { handles::close(number) };
    }
}

/// A pane's terminal: the pipes to its keeper, its program, its threads.
pub struct Pty {
    shared: Arc<Shared>,
    /// Frames for the keeper, in order.
    say: Sender<Vec<u8>>,
    pid: Option<u32>,
}

/// What the pane and its threads share.
struct Shared {
    master: Master,
    state: Mutex<State>,
    turn: Condvar,
    /// Set once the program has ended, after which its pid may be another
    /// process's.
    ended: AtomicBool,
}

#[derive(Default)]
struct State {
    paused: bool,
    /// How many pauses the keeper was asked for, and how many it has
    /// answered: the same once it sends nothing more for the last.
    asked: u64,
    answered: u64,
    /// What was typed while paused.
    input: Vec<u8>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The keeper has paused: the reader waits the pause out.
    fn park(&self) {
        let mut state = self.lock();
        state.answered += 1;
        while state.paused && state.answered == state.asked {
            state = self
                .turn
                .wait(state)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }
}

impl Pty {
    /// `start` for a program `open` has just started. If this fails the
    /// keeper is let go of, which hangs the program up.
    pub fn spawned(
        master: Master,
        pid: Option<u32>,
        id: PaneId,
        generation: u64,
        events: UnboundedSender<PaneEvent>,
    ) -> Result<Pty> {
        Pty::start(master, pid, Vec::new(), false, id, generation, events)
    }

    /// Takes up a terminal: its keeper, which may be paused, the program in
    /// it (`pid`) and what waits to be typed to it. What the program writes
    /// and its end go to `events` as pane `id`'s program `generation`.
    /// `hung_up` is Unix's: a keeper whose program ended says so itself.
    pub fn start(
        master: Master,
        pid: Option<u32>,
        input: Vec<u8>,
        _hung_up: bool,
        id: PaneId,
        generation: u64,
        events: UnboundedSender<PaneEvent>,
    ) -> Result<Pty> {
        let shared = Arc::new(Shared {
            master,
            state: Mutex::default(),
            turn: Condvar::new(),
            ended: AtomicBool::new(false),
        });
        let (say, said) = channel::<Vec<u8>>();
        let writer = shared.clone();
        std::thread::Builder::new()
            .name(format!("pane {id} writer"))
            .spawn(move || {
                while let Ok(frame) = said.recv() {
                    if (&writer.master.input).write_all(&frame).is_err() {
                        return;
                    }
                }
            })?;
        let reader = shared.clone();
        WAITING.fetch_add(1, Ordering::SeqCst);
        let started = std::thread::Builder::new()
            .name(format!("pane {id} reader"))
            .spawn(move || {
                let code = read_loop(&reader, id, generation, &events);
                reader.ended.store(true, Ordering::Release);
                let _ = events.send(PaneEvent::Exited(id, generation, code));
                WAITING.fetch_sub(1, Ordering::SeqCst);
            });
        if let Err(e) = started {
            WAITING.fetch_sub(1, Ordering::SeqCst);
            return Err(e.into());
        }
        let pty = Pty { shared, say, pid };
        pty.tell(Kind::Resume, &[]);
        if !input.is_empty() {
            pty.tell(Kind::Input, &input);
        }
        Ok(pty)
    }

    /// Queues a frame for the keeper; false once it has gone.
    fn tell(&self, kind: Kind, bytes: &[u8]) -> bool {
        self.say.send(frame(kind, bytes)).is_ok()
    }

    /// The pipes' handles, what the keeper says and what it is told, for
    /// handing them over.
    pub fn fds(&self) -> (i32, Option<i32>) {
        let master = &self.shared.master;
        (master.output.number(), Some(master.input.number()))
    }

    /// The program's pid.
    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    /// Whether the program has ended (its pid may be another's now).
    pub fn reaped(&self) -> bool {
        self.shared.ended.load(Ordering::Acquire)
    }

    /// Whether only the program's end is still waited on, as Unix has it
    /// between a terminal closing and its program ending: never here.
    pub fn hung_up(&self) -> bool {
        false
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
        let mut state = self.shared.lock();
        if state.paused {
            state.input.extend_from_slice(bytes);
            return Ok(());
        }
        if self.tell(Kind::Input, bytes) {
            Ok(())
        } else {
            Err(gone())
        }
    }

    /// What was typed while paused, for handing it over.
    pub fn pending_input(&self) -> Vec<u8> {
        self.shared.lock().input.clone()
    }

    /// Gives the terminal its size, which the program learns of when it
    /// changed.
    pub fn resize(&self, size: PtySize) -> std::io::Result<()> {
        self.tell(Kind::Resize, &keeper::size_bytes(size));
        Ok(())
    }

    /// Nothing to do: a program here is told only of a size that changed,
    /// and its console still holds the screen the new build draws.
    pub fn remind_size(&self) {}

    /// The process in front in the terminal: Windows keeps no such thing,
    /// so it is read from what the pane's program has started
    /// (`procinfo::front_of`).
    pub fn foreground_pgid(&self) -> Option<u32> {
        if self.reaped() {
            return None;
        }
        self.pid.map(super::procinfo::front_of)
    }

    /// Hangs the program up, as closing its window does; the keeper ends
    /// what hasn't ended by itself a few seconds after.
    pub fn hang_up(&self) {
        if !self.reaped() {
            self.tell(Kind::HangUp, &[]);
        }
    }

    /// Stops the keeper sending and keeps what is typed from here on;
    /// `parked` says when it has stopped.
    pub fn pause(&self) {
        let mut state = self.shared.lock();
        if !state.paused {
            state.paused = true;
            state.asked += 1;
            self.tell(Kind::Pause, &[]);
        }
    }

    /// Whether, paused, nothing more will be read or written.
    pub fn parked(&self) -> bool {
        let state = self.shared.lock();
        state.paused && (state.answered == state.asked || self.reaped())
    }

    /// Reads again after `pause`, what was typed meanwhile sent first.
    pub fn resume(&self) {
        let mut state = self.shared.lock();
        if !state.paused {
            return;
        }
        state.paused = false;
        self.tell(Kind::Resume, &[]);
        let input = std::mem::take(&mut state.input);
        if !input.is_empty() {
            self.tell(Kind::Input, &input);
        }
        self.shared.turn.notify_all();
    }
}

/// Reads what the keeper says until the program's end, whose code it gives,
/// reading on once the server has stopped listening so the program never
/// waits on it. A keeper that ended without a word gives none.
fn read_loop(
    shared: &Shared,
    id: PaneId,
    generation: u64,
    events: &UnboundedSender<PaneEvent>,
) -> Option<i32> {
    // Its buffer is empty whenever the keeper has paused, since nothing
    // follows `Paused`, so none of what it read is lost in a handover.
    let mut from = BufReader::with_capacity(64 * 1024, &shared.master.output);
    while let Ok((kind, bytes)) = keeper::read_frame(&mut from) {
        match kind {
            k if k == Kind::Output as u8 => {
                let _ = events.send(PaneEvent::Output(id, generation, bytes));
            }
            k if k == Kind::Paused as u8 => shared.park(),
            k if k == Kind::Exited as u8 => {
                return bytes.try_into().ok().map(i32::from_le_bytes);
            }
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};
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

    /// As a server does with a pane it hands over: the program goes on as its
    /// terminal is taken up by its handles, with nothing written lost and
    /// what was typed meanwhile typed once.
    #[test]
    fn a_paused_terminal_is_taken_up_by_its_handles_with_nothing_lost() {
        let (first, mut rx) = start(
            3,
            &[
                "cmd",
                "/v:on",
                "/c",
                "(for /l %i in (1,1,400) do @echo line-%i.) & set /p x= & echo got:!x!",
            ],
        );
        let mut seen = String::new();
        read_until(&first, &mut rx, &mut seen, |s| s.contains("line-20."));
        first.pause();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !first.parked() {
            assert!(Instant::now() < deadline, "it never paused");
            std::thread::sleep(Duration::from_millis(1));
        }
        first.write(b"typed\r").unwrap();
        // Everything sent before the pause has been read.
        while let Ok(event) = rx.try_recv() {
            if let PaneEvent::Output(_, _, bytes) = event {
                seen.push_str(&String::from_utf8_lossy(&bytes));
            }
        }
        std::thread::sleep(Duration::from_millis(100));
        assert!(rx.try_recv().is_err(), "nothing is read while paused");

        let (fd, fd_input) = first.fds();
        let pane = HandedPane {
            id: PaneId(3),
            fd,
            fd_input,
            pid: first.pid(),
            cols: SIZE.cols,
            rows: SIZE.rows,
            input: first.pending_input(),
            hung_up: false,
            screen: String::new(),
            tail: Vec::new(),
        };
        let (tx, mut rx) = unbounded_channel();
        let master = handed(&pane).unwrap();
        let second = Pty::start(master, pane.pid, pane.input, false, pane.id, 2, tx).unwrap();
        let mut end = read_until(&second, &mut rx, &mut seen, |s| s.contains("got:typed"));
        while end.is_none() {
            end = read_until(&second, &mut rx, &mut seen, |_| false);
        }
        assert_eq!(end, Some(Some(0)), "{seen:?}");
        assert!(seen.contains("got:typed"), "{seen:?}");
        for n in 1..=400 {
            assert!(seen.contains(&format!("line-{n}.")), "line {n}: {seen:?}");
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

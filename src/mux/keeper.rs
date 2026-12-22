//! A pane's keeper, on Windows: a small process of its own (`switchboard
//! server --keeper`) that has the pane's pseudo-console and the program in
//! it, so the server can be replaced by a new build (src/mux/upgrade.rs)
//! without the program noticing. Windows gives a pseudo-console to no other
//! process than the one that made it, so the server never has one: it holds
//! the two pipes to the keeper, its input and its output, which it can hand
//! over as it hands over an attached terminal.
//!
//! A pipe is only ever held by the server and its keeper, so there is
//! nothing to connect to, no name and no secret, and the keeper's input
//! ending means its server has gone, crashed or ended: it hangs the program
//! up, as a Unix terminal does when its last holder goes, and ends. Between
//! two builds both servers hold the pipes, so it never ends there.
//!
//! What goes over the pipes is frames, a kind, a length and the bytes
//! (`Kind`). The keeper started for a pane lives as long as its program,
//! past any number of new builds, and a new build's keeper may be started by
//! an older server (whose file was replaced as it ran), so a frame keeps its
//! meaning for good: something new is a new kind, which a reader that
//! doesn't know it passes over.
//!
//! `Pause` is what makes the handover clean: the keeper answers it with
//! `Paused` after the last output it had begun, and writes nothing more
//! until `Resume`, so the pipe is empty between the two, and all the server
//! sent before it has arrived. What the program writes meanwhile waits in
//! its console, as in a Unix terminal nobody reads.

use std::ffi::OsString;
use std::io::{self, PipeReader, PipeWriter, Read, Write};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::channel;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};
use serde::{Deserialize, Serialize};

/// `switchboard server`'s flag for it.
pub const FLAG: &str = "--keeper";
/// Bytes read from the pseudo-console at a time.
const READ_SIZE: usize = 64 * 1024;
/// How long a program told its console is closing has to end before it is
/// ended, a little past the five seconds Windows gives it.
const CLOSING: Duration = Duration::from_secs(6);

/// What a frame is.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    // To the keeper.
    /// The program to start (`Start`), the first frame.
    Start = 1,
    /// Bytes for the program.
    Input = 2,
    /// The terminal's size: columns, rows and its pixels, two bytes each.
    Resize = 3,
    /// Hang the program up.
    HangUp = 4,
    Pause = 5,
    Resume = 6,
    // To the server.
    /// The program started: its pid, four bytes.
    Started = 65,
    /// It couldn't be: why, in words.
    Failed = 66,
    /// Bytes the program wrote.
    Output = 67,
    Paused = 68,
    /// The program ended: its exit code, four bytes, or none.
    Exited = 69,
}

/// A frame as it is written.
pub fn frame(kind: Kind, bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len() + 5);
    out.push(kind as u8);
    out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(bytes);
    out
}

/// The next frame, its kind as written; nothing is read past it.
pub fn read_frame(from: &mut impl Read) -> io::Result<(u8, Vec<u8>)> {
    let mut head = [0u8; 5];
    from.read_exact(&mut head)?;
    let [kind, len @ ..] = head;
    let mut bytes = vec![0; u32::from_le_bytes(len) as usize];
    from.read_exact(&mut bytes)?;
    Ok((kind, bytes))
}

/// A size as `Kind::Resize` holds it.
pub fn size_bytes(size: PtySize) -> Vec<u8> {
    [size.cols, size.rows, size.pixel_width, size.pixel_height]
        .iter()
        .flat_map(|n| n.to_le_bytes())
        .collect()
}

fn size_of_bytes(bytes: &[u8]) -> Option<PtySize> {
    let n = |i: usize| Some(u16::from_le_bytes(bytes.get(i..i + 2)?.try_into().ok()?));
    Some(PtySize {
        cols: n(0)?,
        rows: n(2)?,
        pixel_width: n(4)?,
        pixel_height: n(6)?,
    })
}

/// The program to start, all of its environment given, none taken from the
/// keeper's own. Something new here is read with a default.
#[derive(Serialize, Deserialize)]
struct Start {
    argv: Vec<OsString>,
    cwd: Option<OsString>,
    env: Vec<(String, String)>,
    cols: u16,
    rows: u16,
}

/// `Kind::Start`'s bytes for a command.
pub fn start_bytes(cmd: &CommandBuilder, size: PtySize) -> Result<Vec<u8>> {
    let env = cmd.iter_full_env_as_str();
    Ok(serde_json::to_vec(&Start {
        argv: cmd.get_argv().clone(),
        cwd: cmd.get_cwd().cloned(),
        env: env.map(|(k, v)| (k.into(), v.into())).collect(),
        cols: size.cols,
        rows: size.rows,
    })?)
}

/// Starts a keeper, giving the pipe it writes to and the one it reads.
pub fn launch() -> Result<(PipeReader, PipeWriter)> {
    let (its_input, input) = io::pipe()?;
    let (output, its_output) = io::pipe()?;
    // A unit test's own program is no switchboard, so its keepers are
    // threads; tests/windows.rs has the real ones.
    #[cfg(test)]
    std::thread::spawn(move || run(its_input, its_output, || {}));
    #[cfg(not(test))]
    {
        let mut command = std::process::Command::new(std::env::current_exe()?);
        command
            .args(["server", FLAG])
            .stdin(its_input)
            .stdout(its_output);
        // No console of its own, which would be one more process a pane.
        switchboard_sys::process::without_console(&mut command)
            .spawn()
            .context("starting the pane's keeper")?;
    }
    Ok((output, input))
}

/// `switchboard server --keeper`.
pub fn main() -> ExitCode {
    use std::os::windows::io::AsHandle;
    // Its own input and output as the pipes they are, with none of the
    // standard library's buffers between.
    let input = io::stdin().as_handle().try_clone_to_owned();
    let output = io::stdout().as_handle().try_clone_to_owned();
    let (Ok(input), Ok(output)) = (input, output) else {
        eprintln!("switchboard server {FLAG} is started by the server, for a pane");
        return ExitCode::from(2);
    };
    // The programs in the pane take Ctrl-C, whatever this process does.
    switchboard_sys::process::take_interrupts();
    run(input.into(), output.into(), || std::process::exit(0));
    ExitCode::SUCCESS
}

/// The pipe to the server, written by whichever thread has something to say.
struct Out {
    state: Mutex<OutState>,
    turn: Condvar,
    /// The program has ended, so its pid may be another's.
    ended: AtomicBool,
}

struct OutState {
    /// `None` once the server has gone.
    pipe: Option<PipeWriter>,
    paused: bool,
}

impl Out {
    fn lock(&self) -> MutexGuard<'_, OutState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Says something, once the server isn't paused. With no server left it
    /// says nothing, so the program is read on and never waits.
    fn say(&self, kind: Kind, bytes: &[u8]) {
        let mut state = self.lock();
        while state.paused {
            state = self
                .turn
                .wait(state)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
        if let Some(pipe) = &mut state.pipe {
            let _ = pipe.write_all(&frame(kind, bytes));
        }
    }

    fn pause(&self, on: bool) {
        let mut state = self.lock();
        if on
            && !state.paused
            && let Some(pipe) = &mut state.pipe
        {
            let _ = pipe.write_all(&frame(Kind::Paused, &[]));
        }
        state.paused = on;
        self.turn.notify_all();
    }

    /// Ends what is left of a program told its console is closing, once it
    /// has had the time Windows gives it.
    fn end_after_closing(&self, pid: Option<u32>) {
        std::thread::sleep(CLOSING);
        if let Some(pid) = pid.filter(|_| !self.ended.load(Ordering::Acquire)) {
            switchboard_sys::process::kill_group(pid.into());
        }
    }

    fn gone(&self) {
        let mut state = self.lock();
        state.pipe = None;
        state.paused = false;
        self.turn.notify_all();
    }
}

type Console = Arc<Mutex<Option<Box<dyn MasterPty + Send>>>>;

/// Closes the pseudo-console, off the caller's thread: closing it can wait
/// until everything in it has ended.
fn close(console: &Console) {
    let held = console
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take();
    if let Some(held) = held {
        std::thread::spawn(move || drop(held));
    }
}

/// Keeps one pane until its program ends, which `ended` is told once the
/// server has been, or its server goes.
fn run(mut input: PipeReader, output: PipeWriter, ended: fn()) {
    let out = Arc::new(Out {
        state: Mutex::new(OutState {
            pipe: Some(output),
            paused: false,
        }),
        turn: Condvar::new(),
        ended: AtomicBool::new(false),
    });
    let (console, pid) = match start(&mut input, &out, ended) {
        Ok(started) => started,
        Err(e) => return out.say(Kind::Failed, format!("{e:#}").as_bytes()),
    };
    let typed = {
        let held = console.lock().unwrap_or_else(|p| p.into_inner());
        held.as_ref().and_then(|c| c.take_writer().ok())
    };
    // Typed on a thread of its own: a program that reads nothing makes it
    // wait, and the server's other words mustn't.
    let (to_program, typing) = channel::<Vec<u8>>();
    if let Some(mut typed) = typed {
        std::thread::spawn(move || {
            while let Ok(bytes) = typing.recv() {
                if typed
                    .write_all(&bytes)
                    .and_then(|()| typed.flush())
                    .is_err()
                {
                    return;
                }
            }
        });
    }
    while let Ok((kind, bytes)) = read_frame(&mut input) {
        match kind {
            k if k == Kind::Input as u8 => {
                let _ = to_program.send(bytes);
            }
            k if k == Kind::Resize as u8 => {
                let console = console.lock().unwrap_or_else(|p| p.into_inner());
                if let (Some(console), Some(size)) = (console.as_ref(), size_of_bytes(&bytes)) {
                    let _ = console.resize(size);
                }
            }
            k if k == Kind::Pause as u8 => out.pause(true),
            k if k == Kind::Resume as u8 => out.pause(false),
            k if k == Kind::HangUp as u8 => {
                close(&console);
                let out = out.clone();
                std::thread::spawn(move || out.end_after_closing(pid));
            }
            _ => {}
        }
    }
    // The server has gone.
    out.gone();
    close(&console);
    out.end_after_closing(pid);
}

/// Starts the program the first frame names in a pseudo-console, with the
/// threads that read it and wait for its end.
fn start(input: &mut PipeReader, out: &Arc<Out>, ended: fn()) -> Result<(Console, Option<u32>)> {
    let (kind, bytes) = read_frame(input).context("reading what to start")?;
    if kind != Kind::Start as u8 {
        return Err(anyhow!("the server said something else first"));
    }
    let start: Start = serde_json::from_slice(&bytes).context("reading what to start")?;
    let mut cmd = CommandBuilder::from_argv(start.argv);
    cmd.env_clear();
    for (key, value) in start.env {
        cmd.env(key, value);
    }
    if let Some(cwd) = start.cwd {
        cmd.cwd(cwd);
    }
    let pair = native_pty_system()
        .openpty(PtySize {
            cols: start.cols,
            rows: start.rows,
            pixel_width: 0,
            pixel_height: 0,
        })
        .context("opening a terminal for the pane")?;
    let mut child = pair
        .slave
        .spawn_command(cmd)
        .context("starting the pane's program")?;
    let pid = child.process_id();
    // The other end holds the same pseudo-console, which closes only once
    // both are let go of.
    drop(pair.slave);
    let mut reader = pair.master.try_clone_reader()?;
    let console: Console = Arc::new(Mutex::new(Some(pair.master)));
    out.say(Kind::Started, &pid.unwrap_or(0).to_le_bytes());
    let to = out.clone();
    let reading = std::thread::spawn(move || {
        let mut buf = vec![0u8; READ_SIZE];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => return,
                Ok(n) => to.say(Kind::Output, &buf[..n]),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => return,
            }
        }
    });
    let (to, closing) = (out.clone(), console.clone());
    std::thread::spawn(move || {
        let code = child.wait().ok().map(|s| s.exit_code());
        to.ended.store(true, Ordering::Release);
        close(&closing);
        // What it wrote last is said before its end is.
        let _ = reading.join();
        let code = code.map(|c| c.to_le_bytes().to_vec()).unwrap_or_default();
        to.say(Kind::Exited, &code);
        to.gone();
        ended();
    });
    Ok((console, pid))
}

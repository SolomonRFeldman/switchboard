//! Switchboard on Windows: a server of the test's own in a temporary home,
//! its panes PowerShell in pseudo-consoles, driven with the commands a
//! script uses and by a client attached in a terminal. The rest of the
//! integration tests stand Unix's programs in for what the server runs.
#![cfg(windows)]

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use portable_pty::{CommandBuilder, PtySize, native_pty_system};

const BIN: &str = env!("CARGO_BIN_EXE_switchboard");
const PATIENCE: Duration = Duration::from_secs(60);

struct Server {
    dir: PathBuf,
    child: Child,
}

impl Server {
    fn start(name: &str) -> Server {
        let dir = std::env::temp_dir().join(format!("sbw-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let config = dir.join(".config/switchboard");
        std::fs::create_dir_all(&config).unwrap();
        // Nothing that reaches a service or the desktop.
        std::fs::write(
            config.join("settings.json"),
            r#"{"github": false, "linear": false, "autopilot": false, "standup_note": false,
                "update_check": false, "keep_awake": false, "phone": false}"#,
        )
        .unwrap();
        let child = Server::command(&dir, &["server"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let server = Server { dir, child };
        server.until("it listens", || server.run(&["list"]).0);
        // The first client's coming opens the first tab.
        server.ok(&["headless", "--size", "140x40"]);
        server.until("a tab", || !server.panes().is_empty());
        server
    }

    fn command(dir: &Path, args: &[&str]) -> Command {
        let mut command = Command::new(BIN);
        command.args(args).current_dir(dir);
        for (key, value) in env(dir) {
            command.env(key, value);
        }
        for key in ["SWITCHBOARD", "SWITCHBOARD_PANE"] {
            command.env_remove(key);
        }
        command
    }

    /// Whether a command went well, and what it printed.
    fn run(&self, args: &[&str]) -> (bool, String) {
        let out = Server::command(&self.dir, args).output().unwrap();
        let said = [out.stdout, out.stderr].concat();
        (
            out.status.success(),
            String::from_utf8_lossy(&said).into_owned(),
        )
    }

    fn ok(&self, args: &[&str]) -> String {
        let (ok, said) = self.run(args);
        assert!(ok, "{args:?}: {said}");
        said
    }

    fn until(&self, what: &str, done: impl Fn() -> bool) {
        let deadline = Instant::now() + PATIENCE;
        while !done() {
            assert!(Instant::now() < deadline, "never: {what}");
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn until_pane(&self, pane: &str, text: &str) {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let screen = self.ok(&["capture-pane", "-p", "-t", pane]);
            if screen.contains(text) {
                return;
            }
            assert!(Instant::now() < deadline, "no {text:?} in {pane}: {screen}");
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn list(&self) -> serde_json::Value {
        serde_json::from_str(&self.ok(&["list"])).unwrap()
    }

    fn panes(&self) -> Vec<serde_json::Value> {
        self.list()["sessions"][0]["tabs"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|tab| tab["panes"].as_array().unwrap().clone())
            .collect()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.run(&["kill-server"]);
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.child.try_wait().is_ok_and(|s| s.is_none()) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        // A client ends a moment after its server, its files open until then.
        while std::fs::remove_dir_all(&self.dir).is_err() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

fn env(dir: &Path) -> Vec<(&'static str, String)> {
    let at = |p: &str| dir.join(p).to_string_lossy().into_owned();
    vec![
        ("HOME", at("")),
        ("USERPROFILE", at("")),
        ("SWITCHBOARD_STATE_DIR", String::new()),
    ]
}

#[test]
fn a_pane_runs_powershell_takes_keys_and_is_split() {
    let server = Server::start("pane");
    server.ok(&["send-keys", "-t", "%1", "echo ('typed' + '-é')", "Enter"]);
    server.until_pane("%1", "typed-é");

    server.ok(&["split", "-R", "-t", "%1"]);
    server.until("a second pane", || server.panes().len() == 2);
    let second = server.panes()[1]["id"].as_str().unwrap().to_string();
    // What runs in front of the shell is read from the processes.
    server.ok(&["send-keys", "-t", &second, "ping -n 60 127.0.0.1", "Enter"]);
    server.until("ping in front", || {
        server.panes()[1]["command"]
            .as_str()
            .is_some_and(|c| c.eq_ignore_ascii_case("ping"))
    });
    server.ok(&["kill-pane", "-t", &second]);
    server.until("one pane again", || server.panes().len() == 1);

    // The shell ending ends its pane.
    server.ok(&["new-tab", "-n", "other"]);
    server.until("another tab", || server.panes().len() == 2);
    let other = server.panes()[1]["id"].as_str().unwrap().to_string();
    server.ok(&["send-keys", "-t", &other, "exit", "Enter"]);
    server.until("its tab closed", || server.panes().len() == 1);
}

#[test]
fn the_queue_s_cargo_comes_first_on_a_pane_s_path() {
    let server = Server::start("queue");
    let cargo = server
        .dir
        .join(".local/share/switchboard/bin")
        .join("cargo.exe");
    server.until("the queue's cargo", || cargo.is_file());
    // Not PowerShell, whose profile here may set the PATH again.
    server.ok(&["new-tab", "-n", "where", "--", "cmd", "/k", "where cargo"]);
    server.until("the tab", || server.panes().len() == 2);
    let pane = server.panes()[1]["id"].as_str().unwrap().to_string();
    server.until_pane(&pane, "cargo.exe");
    let screen = server.ok(&["capture-pane", "-p", "-t", &pane]);
    let first = screen.find("cargo.exe").unwrap();
    let words: String = screen[..first].split_whitespace().collect();
    assert!(words.ends_with(r"switchboard\bin\"), "{screen}");
}

#[test]
fn a_client_in_a_terminal_draws_the_workspace_and_types_into_it() {
    let server = Server::start("client");
    let pty = native_pty_system()
        .openpty(PtySize {
            rows: 40,
            cols: 140,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
    let mut command = CommandBuilder::new(BIN);
    command.cwd(&server.dir);
    for (key, value) in env(&server.dir) {
        command.env(key, value);
    }
    command.env_remove("SWITCHBOARD");
    command.env_remove("SWITCHBOARD_PANE");
    let mut child = pty.slave.spawn_command(command).unwrap();
    drop(pty.slave);
    let mut reader = pty.master.try_clone_reader().unwrap();
    let mut writer = pty.master.take_writer().unwrap();
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        while let Ok(n) = reader.read(&mut buf) {
            if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });
    // A pseudo-console asks where the cursor is before anything runs.
    writer.write_all(b"\x1b[1;1R").unwrap();
    let mut drawn = String::new();
    let deadline = Instant::now() + PATIENCE;
    while !drawn.contains("M-c") {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(bytes) => drawn.push_str(&String::from_utf8_lossy(&bytes)),
            Err(_) => assert!(Instant::now() < deadline, "it drew {drawn:?}"),
        }
    }
    writer.write_all(b"echo ('from' + '-here')\r").unwrap();
    server.until_pane("%1", "from-here");
    // Resized, the pane follows.
    let cols = || server.panes()[0]["cols"].as_u64().unwrap();
    let before = cols();
    pty.master
        .resize(PtySize {
            rows: 40,
            cols: 110,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
    server.until("the pane narrower", || cols() < before);
    // A new build takes the terminal over as it is, and draws it again.
    server.ok(&["upgrade"]);
    writer.write_all(b"echo ('and' + '-after')\r").unwrap();
    server.until_pane("%1", "and-after");
    let mut drawn = String::new();
    let deadline = Instant::now() + PATIENCE;
    while !drawn.contains("and-after") {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(bytes) => drawn.push_str(&String::from_utf8_lossy(&bytes)),
            Err(_) => assert!(Instant::now() < deadline, "it drew {drawn:?}"),
        }
    }
    assert!(child.try_wait().unwrap().is_none(), "the client stays");
    // Read on, so the client never waits on its terminal as it leaves.
    std::thread::spawn(move || for _ in rx {});
    server.ok(&["detach"]);
    let deadline = Instant::now() + PATIENCE;
    while child.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "the client never left");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(server.run(&["list"]).0, "the server goes on");
}

/// The pids of a pane's program and what it started, by the pane's own word.
fn pid(server: &Server, pane: &str) -> u64 {
    let panes = server.panes();
    let pane = panes.iter().find(|p| p["id"] == pane).unwrap();
    pane["pid"].as_u64().unwrap()
}

#[test]
fn an_upgrade_keeps_the_panes_programs_and_the_terminal_attached() {
    let mut server = Server::start("upgrade");
    server.ok(&["send-keys", "-t", "%1", "$kept = 'as-' + 'it-was'", "Enter"]);
    // A program that writes all through it.
    let count = "for ($i = 1; $i -le 1000; $i++) { \"n$i;\"; if ($i % 5 -eq 0) { sleep -m 10 } }";
    server.ok(&["new-tab", "-n", "counts"]);
    server.until("the tab", || server.panes().len() == 2);
    let counts = server.panes()[1]["id"].as_str().unwrap().to_string();
    server.ok(&["send-keys", "-t", &counts, count, "Enter"]);
    server.until_pane(&counts, "n1");
    let before = [pid(&server, "%1"), pid(&server, &counts)];

    // Twice, since the second hands over what was taken up.
    for _ in 0..2 {
        let said = server.ok(&["upgrade"]);
        assert!(said.contains("keeping 2 panes in 2 tabs"), "{said}");
        assert!(!said.contains("couldn't"), "{said}");
    }
    let screen = server.ok(&["capture-pane", "-t", &counts]);
    assert!(!screen.contains("n1000;"), "it wrote all through them");
    let deadline = Instant::now() + PATIENCE;
    while server.child.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "the first server goes on");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!([pid(&server, "%1"), pid(&server, &counts)], before);
    server.ok(&["send-keys", "-t", "%1", "\"[$kept]\"", "Enter"]);
    server.until_pane("%1", "[as-it-was]");
    server.until_pane(&counts, "n1000;");
    let all = server.ok(&["capture-pane", "-p", "-S", "5000", "-t", &counts]);
    for n in 1..=1000 {
        assert!(all.contains(&format!("n{n};")), "n{n} was lost");
    }

    // Ctrl-C ends what runs in a pane from before and in one the new server
    // opened, which was itself started where Ctrl-C is passed over.
    server.ok(&["new-tab", "-n", "after"]);
    server.until("another tab", || server.panes().len() == 3);
    let after = server.panes()[2]["id"].as_str().unwrap().to_string();
    for pane in [&counts, &after] {
        server.ok(&["send-keys", "-t", pane, "ping -n 60 127.0.0.1", "Enter"]);
        server.until_pane(pane, "TTL=");
        server.ok(&["send-keys", "-t", pane, "C-c"]);
        server.until_pane(pane, "Control-C");
        server.ok(&["send-keys", "-t", pane, "exit", "Enter"]);
    }
    server.until("their tabs closed", || server.panes().len() == 1);
}

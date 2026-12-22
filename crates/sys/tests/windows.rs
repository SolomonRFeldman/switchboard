//! What Windows answers for a file, a link and a process.
#![cfg(windows)]

use std::path::PathBuf;

use switchboard_sys::{fs, process};

struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Dir {
        let dir = std::env::temp_dir().join(format!("sb-sys-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Dir(dir)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn a_folder_and_a_file_can_be_linked_by_anyone() {
    let dir = Dir::new("links");
    std::fs::create_dir(dir.0.join("real")).unwrap();
    std::fs::write(dir.0.join("real/inside"), "x").unwrap();
    fs::symlink("real", dir.0.join("to-dir")).unwrap();
    fs::symlink("real/inside", dir.0.join("to-file")).unwrap();
    assert_eq!(std::fs::read(dir.0.join("to-dir/inside")).unwrap(), b"x");
    assert_eq!(std::fs::read(dir.0.join("to-file")).unwrap(), b"x");
}

#[test]
fn a_socket_is_told_from_a_file() {
    let dir = Dir::new("kind");
    let sock = dir.0.join("sock");
    let _listener = switchboard_sys::net::UnixListener::bind(&sock).unwrap();
    std::fs::write(dir.0.join("file"), "x").unwrap();
    let is_socket = |p: PathBuf| switchboard_sys::is_socket(&std::fs::symlink_metadata(p).unwrap());
    assert!(is_socket(sock));
    assert!(!is_socket(dir.0.join("file")));
    assert!(!is_socket(dir.0.clone()));
}

#[test]
fn this_process_is_read_as_it_is() {
    let me = std::process::id();
    let all = process::list();
    let mine = all.iter().find(|p| p.pid == me).unwrap();
    assert!(!mine.name.ends_with(".exe"), "{}", mine.name);
    assert_eq!(
        process::cwd(me).unwrap(),
        std::env::current_dir().unwrap(),
        "its folder"
    );
    let args: Vec<String> = std::env::args().collect();
    assert_eq!(process::args(me).unwrap(), args);
    assert!(process::started_at(me).unwrap() < std::time::SystemTime::now());
    assert!(process::usage(me).unwrap().1 > 0);
    let system = process::system().unwrap();
    assert!(system.busy <= system.total && system.memory_used < system.memory_total);
}

#[test]
fn a_group_ends_with_everything_it_started() {
    let mut shell = std::process::Command::new("cmd")
        .args(["/c", "ping -n 30 127.0.0.1"])
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let root = shell.id();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let below = loop {
        let below = process::descendants(&process::list(), root);
        if !below.is_empty() {
            break below;
        }
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    assert!(process::kill_group(root.into()));
    shell.wait().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(200));
    assert!(below.iter().all(|p| !process::is_alive((*p).into())));
}

#[test]
fn a_command_line_is_split_as_a_program_reads_it() {
    let args = process::split(r#""C:\Program Files\a.exe" one "two three" a\\b "c\\" \"d\" "" e"#);
    let want = [
        r"C:\Program Files\a.exe",
        "one",
        "two three",
        r"a\\b",
        r"c\",
        r#""d""#,
        "",
        "e",
    ];
    assert_eq!(args, want);
}

/// The helper the test below runs: it leaves a detached program running and
/// ends at once.
#[test]
#[ignore = "run by a_program_left_running_holds_no_pipe_of_ours"]
fn leaves_a_program_running() {
    let mut command = std::process::Command::new("ping");
    command
        .args(["-n", "20", "127.0.0.1"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    process::detach(&mut command);
    println!("left {}", command.spawn().unwrap().id());
}

#[test]
fn a_program_left_running_holds_no_pipe_of_ours() {
    let began = std::time::Instant::now();
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["leaves_a_program_running", "--ignored", "--nocapture"])
        .output()
        .unwrap();
    let took = began.elapsed();
    let said = String::from_utf8_lossy(&out.stdout).into_owned();
    let pid = said
        .split("left ")
        .nth(1)
        .and_then(|r| r.split_whitespace().next()?.parse::<i64>().ok())
        .unwrap_or_else(|| panic!("no pid in {said:?}"));
    assert!(process::is_alive(pid), "it outlives what started it");
    process::kill(pid);
    assert!(
        took < std::time::Duration::from_secs(10),
        "read for {took:?}"
    );
}

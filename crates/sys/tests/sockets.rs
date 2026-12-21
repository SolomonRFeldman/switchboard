//! Sockets at a path do on Windows what Unix's do, blocking and on tokio.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use switchboard_sys::net::{UnixListener, UnixStream};

/// A socket's path of the test's own, removed with it.
struct Sock(PathBuf);

impl Sock {
    fn new(name: &str) -> Sock {
        let path = std::env::temp_dir().join(format!("sb-sys-{name}-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        Sock(path)
    }
}

impl Drop for Sock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[test]
fn a_connection_carries_bytes_both_ways_and_ends() {
    let sock = Sock::new("both");
    let listener = UnixListener::bind(&sock.0).unwrap();
    let mut near = UnixStream::connect(&sock.0).unwrap();
    let (mut far, _) = listener.accept().unwrap();
    near.write_all(b"hello").unwrap();
    near.shutdown(std::net::Shutdown::Write).unwrap();
    let mut got = String::new();
    far.read_to_string(&mut got).unwrap();
    assert_eq!(got, "hello");
    far.write_all(b"back").unwrap();
    drop(far);
    got.clear();
    near.read_to_string(&mut got).unwrap();
    assert_eq!(got, "back");
}

#[test]
fn a_socket_whose_listener_died_refuses_and_can_be_replaced() {
    let sock = Sock::new("stale");
    drop(UnixListener::bind(&sock.0).unwrap());
    assert!(std::fs::symlink_metadata(&sock.0).is_ok(), "its file stays");
    assert!(UnixStream::connect(&sock.0).is_err());
    assert!(
        UnixListener::bind(&sock.0).is_err(),
        "its file is in the way"
    );
    std::fs::remove_file(&sock.0).unwrap();
    let _again = UnixListener::bind(&sock.0).unwrap();
    assert!(UnixStream::connect(&sock.0).is_ok());
}

#[test]
fn a_read_waits_no_longer_than_it_is_told() {
    let (mut near, _far) = UnixStream::pair().unwrap();
    near.set_read_timeout(Some(Duration::from_millis(100)))
        .unwrap();
    let began = Instant::now();
    assert!(near.read(&mut [0; 1]).is_err());
    assert!(began.elapsed() < Duration::from_secs(3));
}

#[test]
fn a_running_process_is_alive_and_an_ended_one_is_not() {
    use switchboard_sys::process::is_alive;
    assert!(is_alive(std::process::id().into()));
    assert!(!is_alive(0));
    assert!(!is_alive(-1));
    let mut child = std::process::Command::new("git")
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let pid = i64::from(child.id());
    child.wait().unwrap();
    assert!(!is_alive(pid));
}

#[cfg(feature = "async")]
mod on_tokio {
    use super::*;
    use switchboard_sys::aio;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn a_task_reads_writes_splits_and_sees_the_end() {
        let sock = Sock::new("tokio");
        let listener = aio::UnixListener::bind(&sock.0).unwrap();
        let mut near = aio::UnixStream::connect(&sock.0).await.unwrap();
        let (far, _) = listener.accept().await.unwrap();
        let (mut r, mut w) = far.into_split();
        near.write_all(b"ping").await.unwrap();
        let mut buf = [0; 4];
        r.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"ping");
        w.write_all(b"pong").await.unwrap();
        near.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"pong");

        // Together again, and waited on as the server waits on a client.
        let far = r.reunite(w).unwrap();
        let waiting = tokio::time::timeout(Duration::from_millis(100), async {
            loop {
                far.readable().await.unwrap();
                match far.try_read(&mut [0; 8]) {
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                    other => return other,
                }
            }
        });
        assert!(waiting.await.is_err(), "nothing to read yet");
        aio::shut_write(&near);
        far.readable().await.unwrap();
        assert_eq!(far.try_read(&mut [0; 8]).unwrap(), 0, "the end");
        aio::shut_write(&far);
        assert_eq!(near.read(&mut buf).await.unwrap(), 0);
    }

    /// More than a socket's buffer holds, so writes wait and are woken.
    #[tokio::test]
    async fn a_large_write_waits_for_its_reader() {
        let sock = Sock::new("large");
        let listener = aio::UnixListener::bind(&sock.0).unwrap();
        let mut near = aio::UnixStream::connect(&sock.0).await.unwrap();
        let (mut far, _) = listener.accept().await.unwrap();
        let sent: Vec<u8> = (0..8 << 20).map(|n: u32| (n % 251) as u8).collect();
        let copy = sent.clone();
        let writer = tokio::spawn(async move {
            near.write_all(&copy).await.unwrap();
            near.shutdown().await.unwrap();
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        let mut got = Vec::new();
        far.read_to_end(&mut got).await.unwrap();
        writer.await.unwrap();
        assert!(got == sent);
    }

    #[tokio::test]
    async fn a_listener_let_go_of_stops_answering() {
        let sock = Sock::new("gone");
        let listener = aio::UnixListener::bind(&sock.0).unwrap();
        drop(listener);
        let deadline = Instant::now() + Duration::from_secs(5);
        while UnixStream::connect(&sock.0).is_ok() {
            assert!(Instant::now() < deadline, "still listening");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

//! Sockets at a path, for a tokio task. A connection is held as tokio's own
//! `TcpStream`, which waits on any Winsock stream socket. A listener can't
//! be (tokio reads the address each connection came from, and knows only
//! the network's), so a thread of its own waits for each connection and
//! hands it over.

use std::io;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpStream, tcp};
use tokio::sync::{Mutex, mpsc};

use super::net;

/// A connection to a socket at a path.
#[derive(Debug)]
pub struct UnixStream(TcpStream);

impl UnixStream {
    /// Connects off the task: Windows' connect to a socket at a path
    /// answers at once, or refuses.
    pub async fn connect(path: impl AsRef<Path>) -> io::Result<UnixStream> {
        let path = path.as_ref().to_path_buf();
        let stream = tokio::task::spawn_blocking(move || net::UnixStream::connect(path))
            .await
            .map_err(io::Error::other)??;
        stream.set_nonblocking(true)?;
        UnixStream::from_std(stream)
    }

    /// A stream already set not to block, as tokio's own `from_std` asks.
    pub fn from_std(stream: net::UnixStream) -> io::Result<UnixStream> {
        TcpStream::from_std(stream.into_inner()).map(UnixStream)
    }

    pub fn into_std(self) -> io::Result<net::UnixStream> {
        self.0.into_std().map(net::UnixStream::from_inner)
    }

    pub fn into_split(self) -> (OwnedReadHalf, OwnedWriteHalf) {
        let (read, write) = self.0.into_split();
        (OwnedReadHalf(read), OwnedWriteHalf(write))
    }
}

/// `readable`, `writable`, `try_read` and `try_write`, as they are.
impl Deref for UnixStream {
    type Target = TcpStream;
    fn deref(&self) -> &TcpStream {
        &self.0
    }
}

/// Says to the peer that nothing more will be written.
pub fn shut_write(stream: &UnixStream) {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{SD_SEND, SOCKET, shutdown};
    // SAFETY: shuts the writing half of a socket held here.
    unsafe { shutdown(stream.0.as_raw_socket() as SOCKET, SD_SEND) };
}

#[derive(Debug)]
pub struct OwnedReadHalf(tcp::OwnedReadHalf);

#[derive(Debug)]
pub struct OwnedWriteHalf(tcp::OwnedWriteHalf);

impl OwnedReadHalf {
    /// The whole connection again; an error for another connection's half.
    pub fn reunite(self, write: OwnedWriteHalf) -> io::Result<UnixStream> {
        self.0
            .reunite(write.0)
            .map(UnixStream)
            .map_err(io::Error::other)
    }
}

macro_rules! reads {
    ($t:ty) => {
        impl AsyncRead for $t {
            fn poll_read(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
                buf: &mut ReadBuf<'_>,
            ) -> Poll<io::Result<()>> {
                Pin::new(&mut self.0).poll_read(cx, buf)
            }
        }
    };
}

macro_rules! writes {
    ($t:ty) => {
        impl AsyncWrite for $t {
            fn poll_write(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
                buf: &[u8],
            ) -> Poll<io::Result<usize>> {
                Pin::new(&mut self.0).poll_write(cx, buf)
            }
            fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
                Pin::new(&mut self.0).poll_flush(cx)
            }
            fn poll_shutdown(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
            ) -> Poll<io::Result<()>> {
                Pin::new(&mut self.0).poll_shutdown(cx)
            }
        }
    };
}

reads!(UnixStream);
reads!(OwnedReadHalf);
writes!(UnixStream);
writes!(OwnedWriteHalf);

/// How long the thread waits after a connection it couldn't take.
const RETRY: Duration = Duration::from_millis(100);

/// A socket at a path, taking connections on a thread of its own.
#[derive(Debug)]
pub struct UnixListener {
    accepted: Mutex<mpsc::UnboundedReceiver<io::Result<net::UnixStream>>>,
    path: PathBuf,
    closed: Arc<AtomicBool>,
}

impl UnixListener {
    pub fn bind(path: impl AsRef<Path>) -> io::Result<UnixListener> {
        let path = path.as_ref().to_path_buf();
        let listener = net::UnixListener::bind(&path)?;
        let (tx, rx) = mpsc::unbounded_channel();
        let closed = Arc::new(AtomicBool::new(false));
        let done = closed.clone();
        std::thread::Builder::new()
            .name("socket listener".into())
            .spawn(move || {
                loop {
                    let next = listener.accept().map(|(stream, _)| stream);
                    let failed = next.is_err();
                    if done.load(Ordering::SeqCst) || tx.send(next).is_err() {
                        return;
                    }
                    if failed {
                        std::thread::sleep(RETRY);
                    }
                }
            })?;
        Ok(UnixListener {
            accepted: Mutex::new(rx),
            path,
            closed,
        })
    }

    /// The next connection. Dropped before it answers, it takes none.
    pub async fn accept(&self) -> io::Result<(UnixStream, AcceptedFrom)> {
        let stream = self
            .accepted
            .lock()
            .await
            .recv()
            .await
            .ok_or_else(|| io::Error::other("the socket's listener has ended"))??;
        stream.set_nonblocking(true)?;
        Ok((UnixStream::from_std(stream)?, AcceptedFrom(())))
    }
}

/// Where a connection came from, which Windows never says.
#[derive(Debug)]
pub struct AcceptedFrom(());

/// The thread is woken by a last connection, so it lets the socket go.
impl Drop for UnixListener {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::SeqCst);
        let _ = net::UnixStream::connect(&self.path);
    }
}

/// Waits for the computer to close down or you to sign out, the one thing
/// that asks a program without a window to end, as signals do on Unix;
/// false when it can't be heard.
pub async fn shut_down() -> bool {
    match tokio::signal::windows::ctrl_shutdown() {
        Ok(mut asked) => asked.recv().await.is_some(),
        Err(_) => false,
    }
}

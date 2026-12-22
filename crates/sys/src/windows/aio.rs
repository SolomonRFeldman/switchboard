//! Sockets at a path, for a tokio task, each held as tokio's own
//! `TcpStream`, which waits on any Winsock stream socket. A listener is too,
//! never as a `TcpListener`, which reads the address each connection came
//! from and knows only the network's.

use std::io;
use std::ops::Deref;
use std::path::Path;
use std::pin::Pin;
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncWrite, Interest, ReadBuf};
use tokio::net::{TcpStream, tcp};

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

/// A socket at a path, taking connections. It is held as a `TcpStream` too:
/// tokio waits for any Winsock socket to have something to read, which a
/// listening one has when a connection waits.
#[derive(Debug)]
pub struct UnixListener(TcpStream);

impl UnixListener {
    pub fn bind(path: impl AsRef<Path>) -> io::Result<UnixListener> {
        let listener = net::UnixListener::bind(path)?;
        listener.set_nonblocking(true)?;
        UnixListener::from_std(listener)
    }

    /// A listener already set not to block, as tokio's own `from_std` asks.
    pub fn from_std(listener: net::UnixListener) -> io::Result<UnixListener> {
        TcpStream::from_std(listener.into_inner()).map(UnixListener)
    }

    pub fn into_std(self) -> io::Result<net::UnixListener> {
        let socket = self.0.into_std()?.into();
        Ok(net::UnixListener::from_socket(socket))
    }

    /// The next connection. Dropped before it answers, it takes none.
    pub async fn accept(&self) -> io::Result<(UnixStream, AcceptedFrom)> {
        let next = || net::accept_on(&self.0);
        let stream = self.0.async_io(Interest::READABLE, next).await?;
        stream.set_nonblocking(true)?;
        Ok((UnixStream::from_std(stream)?, AcceptedFrom(())))
    }
}

/// Where a connection came from, which Windows never says.
#[derive(Debug)]
pub struct AcceptedFrom(());

/// Waits for the computer to close down or you to sign out, the one thing
/// that asks a program without a window to end, as signals do on Unix;
/// false when it can't be heard.
pub async fn shut_down() -> bool {
    match tokio::signal::windows::ctrl_shutdown() {
        Ok(mut asked) => asked.recv().await.is_some(),
        Err(_) => false,
    }
}

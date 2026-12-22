//! Sockets at a path. Windows has had Unix's own (`AF_UNIX`) since Windows
//! 10 1803, reached through Winsock, but the standard library doesn't give
//! them there. A stream is held as a `TcpStream`, whose reading, writing,
//! timeouts and shutdown are Winsock's for any stream socket; only its
//! addresses would be wrong, and nothing here asks for them. The socket's
//! file is an ordinary one to Windows' permissions: only someone who may
//! write the file may connect, so one in a folder of yours is yours alone.

use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::os::windows::io::{AsRawSocket, FromRawSocket, OwnedSocket, RawSocket};
use std::path::Path;
use std::sync::OnceLock;
use std::time::Duration;

use windows_sys::Win32::Foundation::{HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation};
use windows_sys::Win32::Networking::WinSock::{
    AF_UNIX, FIONBIO, INVALID_SOCKET, SOCK_STREAM, SOCKADDR, SOCKADDR_UN, SOCKET, SOCKET_ERROR,
    WSA_FLAG_NO_HANDLE_INHERIT, WSA_FLAG_OVERLAPPED, WSADATA, WSAGetLastError, WSASocketW,
    WSAStartup, accept, bind, connect, ioctlsocket, listen,
};

/// How many connections wait to be accepted, as the standard library's
/// listeners allow.
const BACKLOG: i32 = 128;

fn last_error() -> io::Error {
    // SAFETY: reads this thread's last Winsock error.
    io::Error::from_raw_os_error(unsafe { WSAGetLastError() })
}

/// Starts Winsock, once, for the process's life.
pub(super) fn start() -> io::Result<()> {
    static STARTED: OnceLock<i32> = OnceLock::new();
    // SAFETY: fills the struct given; Winsock is started once and stays up
    // for the process's life.
    let started = *STARTED.get_or_init(|| unsafe {
        let mut data: WSADATA = std::mem::zeroed();
        WSAStartup(0x0202, &mut data)
    });
    if started != 0 {
        return Err(io::Error::from_raw_os_error(started));
    }
    Ok(())
}

/// A new socket, closed on every way out, that no program started holds.
fn socket() -> io::Result<OwnedSocket> {
    start()?;
    // SAFETY: makes a socket, owned from here on.
    unsafe {
        let s = WSASocketW(
            AF_UNIX.into(),
            SOCK_STREAM,
            0,
            std::ptr::null(),
            0,
            WSA_FLAG_OVERLAPPED | WSA_FLAG_NO_HANDLE_INHERIT,
        );
        if s == INVALID_SOCKET {
            return Err(last_error());
        }
        Ok(OwnedSocket::from_raw_socket(s as RawSocket))
    }
}

/// The address of a path: its UTF-8 bytes, 107 at most, as Windows takes it.
fn address(path: &Path) -> io::Result<SOCKADDR_UN> {
    let text = path.to_str().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "a socket's path must be text")
    })?;
    // SAFETY: a struct of plain numbers.
    let mut addr: SOCKADDR_UN = unsafe { std::mem::zeroed() };
    addr.sun_family = AF_UNIX;
    if text.is_empty() || text.contains('\0') || text.len() >= addr.sun_path.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a socket's path must be shorter than 108 bytes",
        ));
    }
    for (to, from) in addr.sun_path.iter_mut().zip(text.bytes()) {
        *to = from as _;
    }
    Ok(addr)
}

fn set_nonblocking(socket: &impl AsRawSocket, on: bool) -> io::Result<()> {
    let mut on = u32::from(on);
    // SAFETY: sets a flag of a socket held by the caller.
    if unsafe { ioctlsocket(socket.as_raw_socket() as SOCKET, FIONBIO, &mut on) } != 0 {
        return Err(last_error());
    }
    Ok(())
}

/// A connection to a socket at a path.
#[derive(Debug)]
pub struct UnixStream(TcpStream);

impl UnixStream {
    pub fn connect(path: impl AsRef<Path>) -> io::Result<UnixStream> {
        let addr = address(path.as_ref())?;
        let socket = socket()?;
        // SAFETY: reads the address given, whose size is passed.
        let r = unsafe {
            connect(
                socket.as_raw_socket() as SOCKET,
                (&raw const addr).cast::<SOCKADDR>(),
                size_of::<SOCKADDR_UN>() as i32,
            )
        };
        if r == SOCKET_ERROR {
            return Err(last_error());
        }
        Ok(UnixStream(TcpStream::from(socket)))
    }

    /// Two ends of one connection, through a socket in the temporary folder
    /// that is gone once they have met.
    pub fn pair() -> io::Result<(UnixStream, UnixStream)> {
        use std::sync::atomic::{AtomicU32, Ordering};
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("sb-pair-{}-{n}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path)?;
        let near = UnixStream::connect(&path);
        let far = near.is_ok().then(|| listener.accept());
        let _ = std::fs::remove_file(&path);
        match (near?, far) {
            (near, Some(far)) => Ok((near, far?.0)),
            (_, None) => Err(io::Error::other("no connection")),
        }
    }

    pub fn try_clone(&self) -> io::Result<UnixStream> {
        self.0.try_clone().map(UnixStream)
    }

    pub fn set_nonblocking(&self, on: bool) -> io::Result<()> {
        self.0.set_nonblocking(on)
    }

    pub fn set_read_timeout(&self, wait: Option<Duration>) -> io::Result<()> {
        self.0.set_read_timeout(wait)
    }

    pub fn set_write_timeout(&self, wait: Option<Duration>) -> io::Result<()> {
        self.0.set_write_timeout(wait)
    }

    pub fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        self.0.shutdown(how)
    }

    pub(super) fn from_socket(socket: OwnedSocket) -> UnixStream {
        UnixStream(TcpStream::from(socket))
    }

    pub(super) fn socket(&self) -> &impl AsRawSocket {
        &self.0
    }

    /// The stream as the type that holds it, for tokio to take up.
    #[cfg(feature = "async")]
    pub(super) fn into_inner(self) -> TcpStream {
        self.0
    }

    /// A stream taken back from tokio.
    #[cfg(feature = "async")]
    pub(super) fn from_inner(stream: TcpStream) -> UnixStream {
        UnixStream(stream)
    }
}

impl Read for UnixStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}

impl Read for &UnixStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        (&self.0).read(buf)
    }
}

impl Write for UnixStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Write for &UnixStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        (&self.0).write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The next connection of a listening socket.
pub(super) fn accept_on(listener: &impl AsRawSocket) -> io::Result<UnixStream> {
    // SAFETY: takes a connection off a socket held by the caller; it is
    // owned from here on.
    let stream = unsafe {
        let s = accept(
            listener.as_raw_socket() as SOCKET,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        );
        if s == INVALID_SOCKET {
            return Err(last_error());
        }
        // No program started holds it, as one `socket` makes.
        SetHandleInformation(s as HANDLE, HANDLE_FLAG_INHERIT, 0);
        TcpStream::from_raw_socket(s as RawSocket)
    };
    // Winsock gives it the listener's own mode, where Unix's blocks.
    stream.set_nonblocking(false)?;
    Ok(UnixStream(stream))
}

/// Where a connection came from, which Windows never says.
#[derive(Debug)]
pub struct SocketAddr(());

/// A socket at a path, taking connections. Its file stays when it is
/// dropped, as Unix's does.
#[derive(Debug)]
pub struct UnixListener(OwnedSocket);

impl UnixListener {
    pub(super) fn from_socket(socket: OwnedSocket) -> UnixListener {
        UnixListener(socket)
    }

    pub(super) fn socket(&self) -> &OwnedSocket {
        &self.0
    }

    /// The socket as the type tokio waits on any of Winsock's with.
    #[cfg(feature = "async")]
    pub(super) fn into_inner(self) -> TcpStream {
        TcpStream::from(self.0)
    }

    pub fn bind(path: impl AsRef<Path>) -> io::Result<UnixListener> {
        let addr = address(path.as_ref())?;
        let socket = socket()?;
        let s = socket.as_raw_socket() as SOCKET;
        // SAFETY: reads the address given, whose size is passed.
        let r = unsafe {
            bind(
                s,
                (&raw const addr).cast::<SOCKADDR>(),
                size_of::<SOCKADDR_UN>() as i32,
            )
        };
        // SAFETY: a socket held here.
        if r == SOCKET_ERROR || unsafe { listen(s, BACKLOG) } == SOCKET_ERROR {
            return Err(last_error());
        }
        Ok(UnixListener(socket))
    }

    pub fn accept(&self) -> io::Result<(UnixStream, SocketAddr)> {
        accept_on(&self.0).map(|stream| (stream, SocketAddr(())))
    }

    pub fn incoming(&self) -> impl Iterator<Item = io::Result<UnixStream>> + '_ {
        std::iter::repeat_with(|| self.accept().map(|(stream, _)| stream))
    }

    pub fn try_clone(&self) -> io::Result<UnixListener> {
        self.0.try_clone().map(UnixListener)
    }

    pub fn set_nonblocking(&self, on: bool) -> io::Result<()> {
        set_nonblocking(&self.0, on)
    }
}

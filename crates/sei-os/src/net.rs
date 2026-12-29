//! Sockets that have a file for their address: only who gets at that can connect.

#[cfg(unix)]
pub use tokio::net::{
    UnixListener, UnixStream,
    unix::{OwnedReadHalf, OwnedWriteHalf, ReadHalf, WriteHalf},
};

#[cfg(unix)]
pub mod blocking {
    pub use std::os::unix::net::{UnixListener, UnixStream};
}

/// Whether `connect` failed because who listened there is just being ended, which Windows calls a
/// lack of buffers. It passes.
pub fn is_ending(connect: &std::io::Error) -> bool {
    const WSAENOBUFS: i32 = 10055;
    cfg!(windows) && connect.raw_os_error() == Some(WSAENOBUFS)
}

/// Say that nothing more comes on `stream`, and give the other end up to `within` to close it too.
pub fn leave(stream: &UnixStream, within: std::time::Duration) {
    let Ok(mut stream) = twin(stream) else {
        return;
    };
    let _ = stream.shutdown(std::net::Shutdown::Write);
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(within));
    let _ = std::io::copy(&mut stream, &mut std::io::sink());
}

#[cfg(unix)]
fn twin(stream: &UnixStream) -> std::io::Result<blocking::UnixStream> {
    use std::os::fd::AsFd;
    Ok(stream.as_fd().try_clone_to_owned()?.into())
}

/// The number of the process at the other end, where the system tells.
pub fn process_of(stream: &UnixStream) -> std::io::Result<Option<u32>> {
    #[cfg(unix)]
    return Ok(stream
        .peer_cred()?
        .pid()
        .and_then(|pid| pid.try_into().ok()));
    #[cfg(windows)]
    {
        let _ = stream;
        Ok(None)
    }
}

/// Whether the other end is known to be a process of another user.
#[cfg(unix)]
pub fn is_of_another_user(stream: &UnixStream) -> bool {
    let us = nix::unistd::geteuid().as_raw();
    !stream.peer_cred().is_ok_and(|peer| peer.uid() == us)
}

/// Whether the other end is known to be a process of another user. Windows does not tell whose it
/// is, so what keeps others out is the folder that the socket is in, and only that.
#[cfg(windows)]
pub fn is_of_another_user(_: &UnixStream) -> bool {
    false
}

#[cfg(windows)]
use windows::twin;
#[cfg(windows)]
pub use windows::{
    OwnedReadHalf, OwnedWriteHalf, ReadHalf, UnixListener, UnixStream, WriteHalf, blocking,
};

/// Windows has these sockets, and neither the standard library nor tokio knows them there. Once one
/// is connected it is used like any other.
#[cfg(windows)]
mod windows {
    use socket2::{Domain, SockAddr, SockRef, Socket, Type};
    use std::{
        io,
        net::{Ipv4Addr, Shutdown, TcpListener},
        path::Path,
        pin::Pin,
        task::{Context, Poll},
    };
    pub use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf, ReadHalf, WriteHalf};
    use tokio::{
        io::{AsyncRead, AsyncWrite, Interest, ReadBuf},
        net::TcpStream,
    };

    /// As many as the standard library lets wait.
    const WAITING: i32 = 128;

    fn bind(at: &Path) -> io::Result<Socket> {
        let socket = Socket::new(Domain::UNIX, Type::STREAM, None)?;
        socket.bind(&SockAddr::unix(at)?)?;
        socket.listen(WAITING)?;
        Ok(socket)
    }

    fn connect(to: &Path) -> io::Result<Socket> {
        let socket = Socket::new(Domain::UNIX, Type::STREAM, None)?;
        socket.connect(&SockAddr::unix(to)?)?;
        Ok(socket)
    }

    fn unblocked(socket: Socket) -> io::Result<TcpStream> {
        socket.set_nonblocking(true)?;
        TcpStream::from_std(socket.into())
    }

    pub fn twin(stream: &UnixStream) -> io::Result<blocking::UnixStream> {
        Ok(blocking::UnixStream(SockRef::from(&stream.0).try_clone()?))
    }

    pub mod blocking {
        use super::*;

        pub struct UnixListener(pub(super) Socket);
        pub struct UnixStream(pub(super) Socket);

        impl UnixListener {
            pub fn bind(at: impl AsRef<Path>) -> io::Result<Self> {
                Ok(Self(super::bind(at.as_ref())?))
            }

            pub fn set_nonblocking(&self, on: bool) -> io::Result<()> {
                self.0.set_nonblocking(on)
            }

            pub fn accept(&self) -> io::Result<(UnixStream, SockAddr)> {
                let (socket, from) = self.0.accept()?;
                Ok((UnixStream(socket), from))
            }
        }

        impl UnixStream {
            pub fn connect(to: impl AsRef<Path>) -> io::Result<Self> {
                Ok(Self(super::connect(to.as_ref())?))
            }

            pub fn shutdown(&self, how: Shutdown) -> io::Result<()> {
                self.0.shutdown(how)
            }

            pub fn set_nonblocking(&self, on: bool) -> io::Result<()> {
                self.0.set_nonblocking(on)
            }

            pub fn set_read_timeout(&self, after: Option<std::time::Duration>) -> io::Result<()> {
                self.0.set_read_timeout(after)
            }
        }

        impl io::Read for UnixStream {
            fn read(&mut self, into: &mut [u8]) -> io::Result<usize> {
                self.0.read(into)
            }
        }

        impl io::Write for UnixStream {
            fn write(&mut self, what: &[u8]) -> io::Result<usize> {
                self.0.write(what)
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
    }

    #[derive(Debug)]
    pub struct UnixListener(TcpStream);

    impl UnixListener {
        pub fn bind(at: impl AsRef<Path>) -> io::Result<Self> {
            Ok(Self(unblocked(bind(at.as_ref())?)?))
        }

        pub fn from_std(listener: blocking::UnixListener) -> io::Result<Self> {
            Ok(Self(unblocked(listener.0)?))
        }

        pub async fn accept(&self) -> io::Result<(UnixStream, SockAddr)> {
            let accept = || SockRef::from(&self.0).accept();
            let (socket, from) = self.0.async_io(Interest::READABLE, accept).await?;
            Ok((UnixStream(unblocked(socket)?), from))
        }
    }

    #[derive(Debug)]
    pub struct UnixStream(TcpStream);

    impl UnixStream {
        pub async fn connect(to: impl AsRef<Path>) -> io::Result<Self> {
            // It never waits: a listener whose queue is full refuses.
            Ok(Self(unblocked(connect(to.as_ref())?)?))
        }

        /// Two that are connected to each other. No file: the folder for one may have too long a
        /// name.
        pub fn pair() -> io::Result<(Self, Self)> {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
            let ours = std::net::TcpStream::connect(listener.local_addr()?)?;
            let us = ours.local_addr()?;
            // Anybody on this computer can connect first.
            let theirs = loop {
                match listener.accept()? {
                    (theirs, from) if from == us => break theirs,
                    _ => {}
                }
            };
            ours.set_nodelay(true)?;
            theirs.set_nodelay(true)?;
            Ok((
                Self(unblocked(ours.into())?),
                Self(unblocked(theirs.into())?),
            ))
        }

        pub fn split(&mut self) -> (ReadHalf<'_>, WriteHalf<'_>) {
            self.0.split()
        }

        pub fn into_split(self) -> (OwnedReadHalf, OwnedWriteHalf) {
            self.0.into_split()
        }

        pub async fn readable(&self) -> io::Result<()> {
            self.0.readable().await
        }

        pub fn try_read(&self, into: &mut [u8]) -> io::Result<usize> {
            self.0.try_read(into)
        }
    }

    impl AsyncRead for UnixStream {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            into: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Pin::new(&mut self.0).poll_read(cx, into)
        }
    }

    impl AsyncWrite for UnixStream {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            what: &[u8],
        ) -> Poll<io::Result<usize>> {
            Pin::new(&mut self.0).poll_write(cx, what)
        }

        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.0).poll_flush(cx)
        }

        fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.0).poll_shutdown(cx)
        }
    }
}

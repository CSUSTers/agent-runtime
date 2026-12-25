use super::RuntimeFetchProxyError;
use rustix::{
    io::ioctl_fionbio,
    net::{
        AddressFamily, RecvFlags, SendAncillaryBuffer, SendFlags, Shutdown, SocketFlags,
        SocketType, recv, sendmsg, shutdown, socketpair,
    },
};
use std::{
    io::{self, IoSlice},
    os::fd::OwnedFd,
    pin::Pin,
    task::{Context, Poll, ready},
};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf, unix::AsyncFd};

/// Returns the end of the runtime, which does not block, and the one of the command.
pub(super) fn command_control_socket_pair() -> Result<(OwnedFd, OwnedFd), RuntimeFetchProxyError> {
    socketpair(
        AddressFamily::UNIX,
        SocketType::SEQPACKET,
        SocketFlags::CLOEXEC,
        None,
    )
    .and_then(|(runtime, command)| {
        ioctl_fionbio(&runtime, true)?;
        Ok((runtime, command))
    })
    .map_err(|error| {
        RuntimeFetchProxyError::new(format!("create command-control socket pair: {error}"))
    })
}

/// The socket of a session. Every call says itself that it must not wait.
pub(super) struct LocalStream(AsyncFd<OwnedFd>);

impl LocalStream {
    pub(super) fn new(socket: OwnedFd) -> io::Result<Self> {
        // SAFETY: the owned descriptor stays open and unchanged as long as the `AsyncFd`.
        Ok(Self(unsafe { AsyncFd::register(socket) }?))
    }
}

impl AsyncRead for &LocalStream {
    fn poll_read(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        loop {
            let mut ready = ready!(self.0.poll_read_ready(context))?;
            let received = ready.try_io(|socket| {
                let (received, _) =
                    recv(socket, buffer.initialize_unfilled(), RecvFlags::DONTWAIT)?;
                Ok(received)
            });
            if let Ok(received) = received {
                buffer.advance(received?);
                return Poll::Ready(Ok(()));
            }
        }
    }
}

impl AsyncWrite for &LocalStream {
    fn poll_write(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.poll_write_vectored(context, &[IoSlice::new(bytes)])
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
        parts: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        loop {
            let mut ready = ready!(self.0.poll_write_ready(context))?;
            let sent = ready.try_io(|socket| {
                let no_descriptors = &mut SendAncillaryBuffer::default();
                let flags = SendFlags::DONTWAIT | SendFlags::NOSIGNAL;
                Ok(sendmsg(socket, parts, no_descriptors, flags)?)
            });
            if let Ok(sent) = sent {
                return Poll::Ready(sent);
            }
        }
    }

    fn is_write_vectored(&self) -> bool {
        true
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(shutdown(&self.0, Shutdown::Write)?))
    }
}

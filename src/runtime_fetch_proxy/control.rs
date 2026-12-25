use super::{
    CommandControlPacket, MAX_COMMAND_CONTROL_PACKET_BYTES,
    binding::CommandContext,
    session::{refuse_local_session, serve_local_session},
};
use rustix::net::{
    AddressFamily, RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags, SocketType,
    getpeername, recvmsg,
    sockopt::{socket_domain, socket_type},
};
use std::{
    io::{self, IoSliceMut},
    mem::MaybeUninit,
    os::fd::OwnedFd,
    sync::Arc,
};
use tokio::io::unix::AsyncFd;

pub(super) struct ReceivedControlPacket {
    pub(super) metadata: CommandControlPacket,
    pub(super) stream: OwnedFd,
}

/// Starts a session for every request of the command until it has used up its number of requests
/// or closes its end.
pub(super) async fn serve_requests(
    endpoint: AsyncFd<OwnedFd>,
    context: Arc<CommandContext>,
    max_requests: u16,
    max_sessions: usize,
) {
    for _ in 0..max_requests {
        let packet = match receive_control_packet(&endpoint).await {
            Ok(packet) => packet,
            Err(error) if error.kind() == io::ErrorKind::InvalidData => continue,
            Err(_) => return,
        };
        // This task counts as well.
        let too_many = context.lifecycle.running_tasks() > max_sessions;
        let session = Arc::clone(&context);
        context.lifecycle.spawn(async move {
            if too_many {
                refuse_local_session(packet).await;
            } else {
                serve_local_session(packet, &session).await;
            }
        });
    }
}

async fn receive_control_packet(endpoint: &AsyncFd<OwnedFd>) -> io::Result<ReceivedControlPacket> {
    loop {
        let mut ready = endpoint.readable().await?;
        if let Ok(received) = ready.try_io(|endpoint| recv_control_packet(endpoint.get_ref())) {
            let (payload, stream) = received?;
            let metadata: CommandControlPacket = serde_json::from_slice(&payload)?;
            metadata
                .validate()
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
            return Ok(ReceivedControlPacket { metadata, stream });
        }
    }
}

/// Descriptors that are not returned are closed.
fn recv_control_packet(endpoint: &OwnedFd) -> io::Result<(Vec<u8>, OwnedFd)> {
    let mut payload = vec![0; MAX_COMMAND_CONTROL_PACKET_BYTES];
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(2))];
    let mut ancillary = RecvAncillaryBuffer::new(&mut space);
    let received = recvmsg(
        endpoint,
        &mut [IoSliceMut::new(&mut payload)],
        &mut ancillary,
        RecvFlags::CMSG_CLOEXEC,
    )?;
    if received.bytes == 0 {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    payload.truncate(received.bytes);
    let mut descriptors = ancillary
        .drain()
        .filter_map(|message| match message {
            RecvAncillaryMessage::ScmRights(descriptors) => Some(descriptors),
            _ => None,
        })
        .flatten();
    let truncated = ReturnFlags::TRUNC | ReturnFlags::CTRUNC;
    match (descriptors.next(), descriptors.next()) {
        (Some(stream), None)
            if !received.flags.intersects(truncated)
                && socket_type(&stream) == Ok(SocketType::STREAM)
                && socket_domain(&stream) == Ok(AddressFamily::UNIX)
                && getpeername(&stream).is_ok() =>
        {
            Ok((payload, stream))
        }
        _ => Err(io::ErrorKind::InvalidData.into()),
    }
}

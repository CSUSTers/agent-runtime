use super::NO_MORE_REQUESTS;
use crate::{
    exec::COMMAND_CONTROL_FD,
    fetch_cli::{FetchError, FetchErrorKind},
    runtime_fetch_proxy::{CommandControlPacket, MAX_COMMAND_CONTROL_PACKET_BYTES},
};
use rustix::net::{SendAncillaryBuffer, SendAncillaryMessage, SendFlags, sendmsg};
use std::{
    env,
    io::{self, IoSlice},
    mem::MaybeUninit,
    os::fd::{AsFd as _, BorrowedFd},
};
use tokio::net::UnixStream;

pub(super) fn control_fd() -> Result<BorrowedFd<'static>, FetchError> {
    let expected = COMMAND_CONTROL_FD.to_string();
    if env::var("AGENT_FETCH_CONTROL_FD").is_ok_and(|value| value == expected) {
        // SAFETY: nothing in this program closes it.
        return Ok(unsafe { BorrowedFd::borrow_raw(COMMAND_CONTROL_FD) });
    }
    Err(network(
        "fetch only works in a command that the runtime executes",
    ))
}

pub(super) fn create_and_transfer_session(
    control: BorrowedFd<'_>,
    packet: &CommandControlPacket,
) -> Result<UnixStream, FetchError> {
    let payload = serde_json::to_vec(packet)
        .map_err(|error| network(format!("encode fetch request metadata failed: {error}")))?;
    if payload.len() > MAX_COMMAND_CONTROL_PACKET_BYTES {
        return Err(network(format!(
            "fetch request metadata exceeds {} byte limit",
            MAX_COMMAND_CONTROL_PACKET_BYTES
        )));
    }
    let (client, runtime) = UnixStream::pair()
        .map_err(|error| network(format!("create local fetch session failed: {error}")))?;
    let descriptors = [runtime.as_fd()];
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut ancillary = SendAncillaryBuffer::new(&mut space);
    let fits = ancillary.push(SendAncillaryMessage::ScmRights(&descriptors));
    assert!(fits, "the space is for one descriptor");
    let flags = SendFlags::DONTWAIT | SendFlags::NOSIGNAL;
    match sendmsg(control, &[IoSlice::new(&payload)], &mut ancillary, flags) {
        Ok(_) => Ok(client),
        Err(error) => Err(network(match io::Error::from(error).kind() {
            io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset => {
                NO_MORE_REQUESTS.to_string()
            }
            _ => format!("transfer local fetch session failed: {error}"),
        })),
    }
}

fn network(message: impl Into<String>) -> FetchError {
    FetchError::new(FetchErrorKind::NetworkProtocol, message)
}

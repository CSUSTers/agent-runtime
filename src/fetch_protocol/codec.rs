use super::*;
use bytes::{Buf, BufMut as _, BytesMut};
use serde::{Deserialize, Serialize};
use std::{borrow::Cow, ops::RangeInclusive};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};

const FRAME_HEADER_BYTES: usize = 5;

pub async fn write_client_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    frame: &ClientFrame,
) -> Result<(), ProtocolError> {
    let (kind, payload) = match frame {
        ClientFrame::Hello(value) => metadata(CLIENT_HELLO, value)?,
        ClientFrame::Auth(value) => metadata(CLIENT_AUTH, value)?,
        ClientFrame::Request(value) => metadata(CLIENT_REQUEST, value)?,
        ClientFrame::BodyChunk(bytes) => (CLIENT_BODY_CHUNK, body(bytes)?),
        ClientFrame::BodyEnd => (CLIENT_BODY_END, Cow::Borrowed(&[][..])),
        ClientFrame::Cancel => (CLIENT_CANCEL, Cow::Borrowed(&[][..])),
        ClientFrame::Probe(value) => metadata(CLIENT_PROBE, value)?,
    };
    write_raw(writer, kind, &payload).await
}

pub async fn write_broker_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    frame: &BrokerFrame,
) -> Result<(), ProtocolError> {
    let (kind, payload) = match frame {
        BrokerFrame::Hello(value) => metadata(BROKER_HELLO, value)?,
        BrokerFrame::Authenticated => (BROKER_AUTHENTICATED, Cow::Borrowed(&[][..])),
        BrokerFrame::Continue => (BROKER_CONTINUE, Cow::Borrowed(&[][..])),
        BrokerFrame::ResponseHead(value) => metadata(BROKER_RESPONSE_HEAD, value)?,
        BrokerFrame::ResponseChunk(bytes) => (BROKER_RESPONSE_CHUNK, body(bytes)?),
        BrokerFrame::ResponseEnd(value) => metadata(BROKER_RESPONSE_END, value)?,
        BrokerFrame::Error(value) => metadata(BROKER_ERROR, value)?,
        BrokerFrame::Ready(value) => metadata(BROKER_READY, value)?,
    };
    write_raw(writer, kind, &payload).await
}

pub async fn read_client_frame<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<ClientFrame, ProtocolError> {
    FrameReader::new(reader).client_frame().await
}

pub async fn read_broker_frame<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<BrokerFrame, ProtocolError> {
    FrameReader::new(reader).broker_frame().await
}

pub async fn write_local_client_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    frame: &LocalClientFrame,
) -> Result<(), ProtocolError> {
    let (kind, payload) = match frame {
        LocalClientFrame::BodyChunk(bytes) => (LOCAL_BODY_CHUNK, body(bytes)?),
        LocalClientFrame::BodyEnd => (LOCAL_BODY_END, Cow::Borrowed(&[][..])),
        LocalClientFrame::Cancel => (LOCAL_CANCEL, Cow::Borrowed(&[][..])),
    };
    write_raw(writer, kind, &payload).await
}

pub async fn read_local_client_frame<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<LocalClientFrame, ProtocolError> {
    FrameReader::new(reader).local_client_frame().await
}

pub async fn write_local_runtime_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    frame: &LocalRuntimeFrame,
) -> Result<(), ProtocolError> {
    let (kind, payload) = match frame {
        LocalRuntimeFrame::Continue => (LOCAL_CONTINUE, Cow::Borrowed(&[][..])),
        LocalRuntimeFrame::ResponseHead(value) => metadata(LOCAL_RESPONSE_HEAD, value)?,
        LocalRuntimeFrame::ResponseChunk(bytes) => (LOCAL_RESPONSE_CHUNK, body(bytes)?),
        LocalRuntimeFrame::ResponseEnd(value) => metadata(LOCAL_RESPONSE_END, value)?,
        LocalRuntimeFrame::Error(value) => metadata(LOCAL_ERROR, value)?,
    };
    write_raw(writer, kind, &payload).await
}

pub async fn read_local_runtime_frame<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<LocalRuntimeFrame, ProtocolError> {
    FrameReader::new(reader).local_runtime_frame().await
}

fn decode_versioned<T: for<'de> Deserialize<'de> + Versioned>(
    payload: &[u8],
) -> Result<T, ProtocolError> {
    let value: T = serde_json::from_slice(payload).map_err(|_| ProtocolError::MalformedMetadata)?;
    if value.version() != FETCH_PROTOCOL_VERSION {
        return Err(ProtocolError::UnsupportedVersion(value.version()));
    }
    Ok(value)
}

fn metadata<'a, T: Serialize>(kind: u8, value: &T) -> Result<(u8, Cow<'a, [u8]>), ProtocolError> {
    let payload = serde_json::to_vec(value).map_err(|_| ProtocolError::MalformedMetadata)?;
    if payload.len() > MAX_METADATA_BYTES {
        return Err(ProtocolError::MetadataTooLarge {
            size: payload.len(),
            limit: MAX_METADATA_BYTES,
        });
    }
    Ok((kind, Cow::Owned(payload)))
}

fn body(bytes: &Bytes) -> Result<Cow<'_, [u8]>, ProtocolError> {
    if bytes.len() > MAX_BODY_FRAME_BYTES {
        return Err(ProtocolError::FrameTooLarge {
            size: bytes.len(),
            limit: MAX_BODY_FRAME_BYTES,
        });
    }
    Ok(Cow::Borrowed(bytes.as_ref()))
}

fn empty<T>(payload: &[u8], value: T) -> Result<T, ProtocolError> {
    if payload.is_empty() {
        Ok(value)
    } else {
        Err(ProtocolError::UnexpectedPayload)
    }
}

async fn write_raw<W: AsyncWrite + Unpin>(
    writer: &mut W,
    kind: u8,
    payload: &[u8],
) -> Result<(), ProtocolError> {
    let mut header = [0_u8; FRAME_HEADER_BYTES];
    header[0] = kind;
    header[1..].copy_from_slice(&(payload.len() as u32).to_be_bytes());
    let mut frame = Buf::chain(&header[..], payload);
    writer.write_all_buf(&mut frame).await?;
    Ok(())
}

/// Writes frames to one connection. When a future of its methods is dropped, for example by a
/// timeout, the frame may be incomplete: see `interrupted`.
pub struct FrameWriter<W> {
    writer: W,
    interrupted: bool,
}

impl<W: AsyncWrite + Unpin> FrameWriter<W> {
    pub fn new(writer: W) -> Self {
        Self {
            writer,
            interrupted: false,
        }
    }

    pub async fn send(&mut self, frame: &BrokerFrame) -> Result<(), ProtocolError> {
        self.interrupted = true;
        let result = write_broker_frame(&mut self.writer, frame).await;
        self.interrupted = matches!(result, Err(ProtocolError::Io(_)));
        result
    }

    pub async fn send_local(&mut self, frame: &LocalRuntimeFrame) -> Result<(), ProtocolError> {
        self.interrupted = true;
        let result = write_local_runtime_frame(&mut self.writer, frame).await;
        self.interrupted = matches!(result, Err(ProtocolError::Io(_)));
        result
    }

    /// True after a part of a frame: the peer would read the next frame as the rest of it.
    pub fn interrupted(&self) -> bool {
        self.interrupted
    }
}

/// Reads frames from one connection. A future of its methods can be dropped, for example by
/// `select!`: the part of a frame that has arrived is kept for the next call.
pub struct FrameReader<R> {
    reader: R,
    buffer: BytesMut,
}

impl<R: AsyncRead + Unpin> FrameReader<R> {
    pub fn new(reader: R) -> Self {
        Self {
            reader,
            buffer: BytesMut::new(),
        }
    }

    pub async fn client_frame(&mut self) -> Result<ClientFrame, ProtocolError> {
        let (kind, payload) = self.next(CLIENT_HELLO..=CLIENT_PROBE).await?;
        match kind {
            CLIENT_HELLO => decode_versioned(&payload).map(ClientFrame::Hello),
            CLIENT_AUTH => decode_versioned(&payload).map(ClientFrame::Auth),
            CLIENT_REQUEST => decode_versioned(&payload).map(ClientFrame::Request),
            CLIENT_BODY_CHUNK => Ok(ClientFrame::BodyChunk(payload)),
            CLIENT_BODY_END => empty(&payload, ClientFrame::BodyEnd),
            CLIENT_CANCEL => empty(&payload, ClientFrame::Cancel),
            CLIENT_PROBE => decode_versioned(&payload).map(ClientFrame::Probe),
            _ => Err(ProtocolError::UnknownFrame(kind)),
        }
    }

    pub async fn broker_frame(&mut self) -> Result<BrokerFrame, ProtocolError> {
        let (kind, payload) = self.next(BROKER_HELLO..=BROKER_READY).await?;
        match kind {
            BROKER_HELLO => decode_versioned(&payload).map(BrokerFrame::Hello),
            BROKER_AUTHENTICATED => empty(&payload, BrokerFrame::Authenticated),
            BROKER_CONTINUE => empty(&payload, BrokerFrame::Continue),
            BROKER_RESPONSE_HEAD => decode_versioned(&payload).map(BrokerFrame::ResponseHead),
            BROKER_RESPONSE_CHUNK => Ok(BrokerFrame::ResponseChunk(payload)),
            BROKER_RESPONSE_END => decode_versioned(&payload).map(BrokerFrame::ResponseEnd),
            BROKER_ERROR => decode_versioned(&payload).map(BrokerFrame::Error),
            BROKER_READY => decode_versioned(&payload).map(BrokerFrame::Ready),
            _ => Err(ProtocolError::UnknownFrame(kind)),
        }
    }

    pub async fn local_client_frame(&mut self) -> Result<LocalClientFrame, ProtocolError> {
        let (kind, payload) = self.next(LOCAL_BODY_CHUNK..=LOCAL_CANCEL).await?;
        match kind {
            LOCAL_BODY_CHUNK => Ok(LocalClientFrame::BodyChunk(payload)),
            LOCAL_BODY_END => empty(&payload, LocalClientFrame::BodyEnd),
            LOCAL_CANCEL => empty(&payload, LocalClientFrame::Cancel),
            _ => Err(ProtocolError::UnknownFrame(kind)),
        }
    }

    pub async fn local_runtime_frame(&mut self) -> Result<LocalRuntimeFrame, ProtocolError> {
        let (kind, payload) = self.next(LOCAL_CONTINUE..=LOCAL_ERROR).await?;
        match kind {
            LOCAL_CONTINUE => empty(&payload, LocalRuntimeFrame::Continue),
            LOCAL_RESPONSE_HEAD => decode_versioned(&payload).map(LocalRuntimeFrame::ResponseHead),
            LOCAL_RESPONSE_CHUNK => Ok(LocalRuntimeFrame::ResponseChunk(payload)),
            LOCAL_RESPONSE_END => decode_versioned(&payload).map(LocalRuntimeFrame::ResponseEnd),
            LOCAL_ERROR => decode_versioned(&payload).map(LocalRuntimeFrame::Error),
            _ => Err(ProtocolError::UnknownFrame(kind)),
        }
    }

    async fn next(&mut self, known: RangeInclusive<u8>) -> Result<(u8, Bytes), ProtocolError> {
        self.fill(FRAME_HEADER_BYTES).await?;
        let kind = self.buffer[0];
        if !known.contains(&kind) {
            return Err(ProtocolError::UnknownFrame(kind));
        }
        let size = u32::from_be_bytes(self.buffer[1..FRAME_HEADER_BYTES].try_into().unwrap());
        let size = size as usize;
        let limit = match kind {
            CLIENT_BODY_CHUNK | BROKER_RESPONSE_CHUNK | LOCAL_BODY_CHUNK | LOCAL_RESPONSE_CHUNK => {
                MAX_BODY_FRAME_BYTES
            }
            _ => MAX_METADATA_BYTES,
        };
        if size > limit {
            return Err(ProtocolError::FrameTooLarge { size, limit });
        }
        self.fill(FRAME_HEADER_BYTES + size).await?;
        let payload = self.buffer.split().freeze().split_off(FRAME_HEADER_BYTES);
        Ok((kind, payload))
    }

    /// Never reads more than `length`, so nothing is lost if another reader takes over.
    async fn fill(&mut self, length: usize) -> io::Result<()> {
        while self.buffer.len() < length {
            let missing = length - self.buffer.len();
            self.buffer.reserve(missing);
            let mut limited = (&mut self.buffer).limit(missing);
            if self.reader.read_buf(&mut limited).await? == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
        }
        Ok(())
    }
}

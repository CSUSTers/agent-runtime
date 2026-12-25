use super::{
    BodySource, FetchError, FetchErrorKind, FormPart,
    client::send_frame,
    workspace_io::{InputFile, open_input},
};
use crate::fetch_protocol::{LocalClientFrame, MAX_BODY_FRAME_BYTES};
use bytes::Bytes;
use std::io::Read as _;
use tokio::{
    io::{AsyncRead, AsyncReadExt as _},
    net::unix::OwnedWriteHalf,
};

const FILE_BUFFER_BYTES: usize = 32 * 1024;
pub(crate) struct PreparedBody {
    kind: PreparedKind,
    declared_len: Option<u64>,
    max_bytes: u64,
}

enum PreparedKind {
    Empty,
    Pieces(Vec<Vec<u8>>),
    RawFile(InputFile),
    RawStdin,
    Multipart(Vec<PreparedPart>),
}

enum PreparedPart {
    Bytes(Vec<u8>),
    File(InputFile),
}

impl PreparedBody {
    pub fn prepare(
        source: BodySource,
        multipart_boundary: Option<&str>,
        max_bytes: u64,
    ) -> Result<Self, FetchError> {
        let kind = match source {
            BodySource::Empty => PreparedKind::Empty,
            BodySource::Json(fields) => {
                let mut pieces = vec![b"{".to_vec()];
                for (index, field) in fields.into_iter().enumerate() {
                    if index > 0 {
                        pieces.push(b",".to_vec());
                    }
                    pieces.push(serde_json::to_vec(&field.name).map_err(internal)?);
                    pieces.push(b":".to_vec());
                    pieces.push(serde_json::to_vec(&field.value).map_err(internal)?);
                }
                pieces.push(b"}".to_vec());
                PreparedKind::Pieces(pieces)
            }
            BodySource::Form(fields) => {
                let mut pieces = Vec::new();
                for (index, field) in fields.into_iter().enumerate() {
                    if index > 0 {
                        pieces.push(b"&".to_vec());
                    }
                    pieces.push(form_encode(&field.name));
                    pieces.push(b"=".to_vec());
                    pieces.push(form_encode(&field.value));
                }
                PreparedKind::Pieces(pieces)
            }
            BodySource::RawFile(path) => PreparedKind::RawFile(open_input(&path)?),
            BodySource::RawStdin => PreparedKind::RawStdin,
            BodySource::Multipart(parts) => PreparedKind::Multipart(prepare_multipart(
                parts,
                multipart_boundary.ok_or_else(|| policy("multipart boundary is missing"))?,
            )?),
        };
        let declared_len = match &kind {
            PreparedKind::Empty => Some(0),
            PreparedKind::Pieces(pieces) => {
                Some(pieces.iter().map(|piece| piece.len() as u64).sum::<u64>())
            }
            PreparedKind::RawFile(file) => Some(file.len),
            PreparedKind::RawStdin => None,
            PreparedKind::Multipart(parts) => Some(parts.iter().fold(0_u64, |total, part| {
                total.saturating_add(match part {
                    PreparedPart::Bytes(bytes) => bytes.len() as u64,
                    PreparedPart::File(file) => file.len,
                })
            })),
        };
        if declared_len.is_some_and(|length| length > max_bytes) {
            return Err(too_large(max_bytes));
        }
        Ok(Self {
            kind,
            declared_len,
            max_bytes,
        })
    }

    pub fn declared_len(&self) -> Option<u64> {
        self.declared_len
    }

    pub async fn send<I: AsyncRead + Unpin>(
        mut self,
        stdin: &mut I,
        writer: &mut OwnedWriteHalf,
    ) -> Result<(), FetchError> {
        let mut output = BodyWriter {
            writer: &mut *writer,
            sent: 0,
            max_bytes: self.max_bytes,
        };
        match &mut self.kind {
            PreparedKind::Empty => {}
            PreparedKind::Pieces(pieces) => {
                for piece in pieces {
                    output.send(piece).await?;
                }
            }
            PreparedKind::RawFile(file) => send_file(&mut output, file).await?,
            PreparedKind::RawStdin => send_stdin(&mut output, stdin).await?,
            PreparedKind::Multipart(parts) => {
                for part in parts {
                    match part {
                        PreparedPart::Bytes(bytes) => output.send(bytes).await?,
                        PreparedPart::File(file) => send_file(&mut output, file).await?,
                    }
                }
            }
        }
        if self
            .declared_len
            .is_some_and(|declared| declared != output.sent)
        {
            return Err(policy("input file changed while streaming"));
        }
        send_frame(writer, &LocalClientFrame::BodyEnd).await
    }
}

fn prepare_multipart(
    parts: Vec<FormPart>,
    boundary: &str,
) -> Result<Vec<PreparedPart>, FetchError> {
    let mut prepared = Vec::new();
    for part in parts {
        match part {
            FormPart::Field(field) => prepared.push(PreparedPart::Bytes(
                format!(
                    "--{boundary}\r\nContent-Disposition: form-data; name=\"{}\"\r\n\r\n{}\r\n",
                    field.name, field.value
                )
                .into_bytes(),
            )),
            FormPart::File { name, path } => {
                let file = open_input(&path)?;
                if file.name.contains(['\r', '\n', '"']) {
                    return Err(policy("invalid upload file name"));
                }
                prepared.push(PreparedPart::Bytes(
                    format!(
                        "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"; filename=\"{}\"\r\nContent-Type: application/octet-stream\r\n\r\n",
                        file.name
                    )
                    .into_bytes(),
                ));
                prepared.push(PreparedPart::File(file));
                prepared.push(PreparedPart::Bytes(b"\r\n".to_vec()));
            }
        }
    }
    prepared.push(PreparedPart::Bytes(
        format!("--{boundary}--\r\n").into_bytes(),
    ));
    Ok(prepared)
}

async fn send_file(output: &mut BodyWriter<'_>, file: &mut InputFile) -> Result<(), FetchError> {
    let mut buffer = [0_u8; FILE_BUFFER_BYTES];
    loop {
        let read = file
            .file
            .read(&mut buffer)
            .map_err(|error| policy(format!("read input file failed: {error}")))?;
        if read == 0 {
            break;
        }
        output.send(&buffer[..read]).await?;
    }
    Ok(())
}

async fn send_stdin<I: AsyncRead + Unpin>(
    output: &mut BodyWriter<'_>,
    stdin: &mut I,
) -> Result<(), FetchError> {
    let mut buffer = [0_u8; FILE_BUFFER_BYTES];
    loop {
        let read = stdin
            .read(&mut buffer)
            .await
            .map_err(|error| policy(format!("read stdin failed: {error}")))?;
        if read == 0 {
            break;
        }
        output.send(&buffer[..read]).await?;
    }
    Ok(())
}

struct BodyWriter<'a> {
    writer: &'a mut OwnedWriteHalf,
    sent: u64,
    max_bytes: u64,
}

impl BodyWriter<'_> {
    async fn send(&mut self, bytes: &[u8]) -> Result<(), FetchError> {
        self.sent += bytes.len() as u64;
        if self.sent > self.max_bytes {
            return Err(too_large(self.max_bytes));
        }
        for chunk in bytes.chunks(MAX_BODY_FRAME_BYTES) {
            let chunk = LocalClientFrame::BodyChunk(Bytes::copy_from_slice(chunk));
            send_frame(self.writer, &chunk).await?;
        }
        Ok(())
    }
}

fn too_large(max_bytes: u64) -> FetchError {
    policy(format!("request body exceeds {max_bytes} byte limit"))
}

fn form_encode(value: &str) -> Vec<u8> {
    let mut encoded = Vec::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                encoded.push(byte)
            }
            b' ' => encoded.push(b'+'),
            _ => encoded.extend_from_slice(format!("%{byte:02X}").as_bytes()),
        }
    }
    encoded
}

fn policy(message: impl Into<String>) -> FetchError {
    FetchError::new(FetchErrorKind::Policy, message)
}

fn internal(error: serde_json::Error) -> FetchError {
    FetchError::new(
        FetchErrorKind::NetworkProtocol,
        format!("encode request metadata failed: {error}"),
    )
}

use super::{RuntimeFetchProxyError, output};
use crate::fetch_protocol::{FETCH_PROTOCOL_VERSION, FetchRequestHead, MAX_METADATA_BYTES};
use serde::{Deserialize, Serialize};

pub const MAX_COMMAND_CONTROL_PACKET_BYTES: usize = MAX_METADATA_BYTES;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandControlPacket {
    pub protocol_version: u16,
    pub request: FetchRequestHead,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_path: Option<String>,
}

impl CommandControlPacket {
    pub fn validate(&self) -> Result<(), RuntimeFetchProxyError> {
        if self.protocol_version != FETCH_PROTOCOL_VERSION
            || self.request.protocol_version != FETCH_PROTOCOL_VERSION
        {
            return Err(RuntimeFetchProxyError::protocol(
                "unsupported command-control protocol version".to_string(),
            ));
        }
        if let Some(path) = &self.output_path {
            output::validate_workspace_output_path(path)?;
        }
        Ok(())
    }
}

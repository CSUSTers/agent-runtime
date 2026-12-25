use super::{PolicyCode, PolicyConfig, PolicyError, policy_error};

#[derive(Clone, Debug)]
pub struct BudgetTracker {
    config: PolicyConfig,
    response_headers: u64,
    response_network: u64,
    response_decoded: u64,
}

impl BudgetTracker {
    pub fn new(config: PolicyConfig) -> Self {
        Self {
            config,
            response_headers: 0,
            response_network: 0,
            response_decoded: 0,
        }
    }

    pub fn record_response_header(&mut self, name: &str, value: &str) -> Result<(), PolicyError> {
        record_limited(
            &mut self.response_headers,
            header_wire_bytes(name.as_bytes(), value.as_bytes()),
            self.config.response_header_bytes,
            "response headers exceed the byte limit",
        )
    }

    pub fn record_response_network_chunk(&mut self, bytes: u64) -> Result<(), PolicyError> {
        record_limited(
            &mut self.response_network,
            bytes,
            self.config.response_network_bytes,
            "network response exceeds the byte limit",
        )
    }

    pub fn record_response_decoded_chunk(&mut self, bytes: u64) -> Result<(), PolicyError> {
        record_limited(
            &mut self.response_decoded,
            bytes,
            self.config.response_decoded_bytes,
            "decoded response exceeds the byte limit",
        )?;
        let ratio_limit = self
            .response_network
            .saturating_mul(self.config.max_decompression_ratio);
        if self.response_decoded > ratio_limit {
            return Err(policy_error(
                PolicyCode::DecompressionRatioExceeded,
                "decoded response exceeds the decompression ratio",
            ));
        }
        Ok(())
    }
}

fn record_limited(
    current: &mut u64,
    bytes: u64,
    limit: u64,
    message: &'static str,
) -> Result<(), PolicyError> {
    *current = current.saturating_add(bytes);
    if *current > limit {
        return Err(policy_error(PolicyCode::BudgetExceeded, message));
    }
    Ok(())
}

/// Size of a header line on the wire: `name: value\r\n`.
pub(super) fn header_wire_bytes(name: &[u8], value: &[u8]) -> u64 {
    (name.len() + value.len() + 4) as u64
}

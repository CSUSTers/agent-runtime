//! Cutting UTF-8 text without splitting a character.

/// Removes a character that continues behind the end.
pub(crate) fn without_partial_end(bytes: &[u8]) -> &[u8] {
    for (index, byte) in bytes.iter().enumerate().rev().take(3) {
        match byte {
            0x80..=0xbf => {}
            0xc0..=0xff => {
                let length = byte.leading_ones() as usize;
                return if index + length > bytes.len() {
                    &bytes[..index]
                } else {
                    bytes
                };
            }
            _ => break,
        }
    }
    bytes
}

/// Removes the rest of a character that began before the start.
pub(super) fn without_partial_start(bytes: &[u8]) -> &[u8] {
    let rest = bytes
        .iter()
        .take(3)
        .take_while(|byte| matches!(byte, 0x80..=0xbf))
        .count();
    &bytes[rest..]
}

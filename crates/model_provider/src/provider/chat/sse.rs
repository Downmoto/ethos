//! Bounded framing for Chat Completions server-sent events.

use super::malformed;
use crate::Error;

pub(super) const MAX_EVENT_BYTES: usize = 256 * 1024;

#[derive(Default)]
pub(super) struct Decoder {
    line: Vec<u8>,
    data: Vec<u8>,
    skip_lf: bool,
    read_first_line: bool,
}

impl Decoder {
    pub(super) fn push(&mut self, byte: u8) -> Result<Option<Vec<u8>>, Error> {
        if std::mem::take(&mut self.skip_lf) && byte == b'\n' {
            return Ok(None);
        }
        if !matches!(byte, b'\r' | b'\n') {
            if self.line.len() == MAX_EVENT_BYTES {
                return Err(malformed());
            }
            self.line.push(byte);
            return Ok(None);
        }
        self.skip_lf = byte == b'\r';
        let mut line = self.line.as_slice();
        if !self.read_first_line {
            self.read_first_line = true;
            line = line.strip_prefix(b"\xef\xbb\xbf").unwrap_or(line);
        }
        let frame = if line.is_empty() && !self.data.is_empty() {
            self.data.pop(); // Remove the final separator between data lines.
            Some(std::mem::take(&mut self.data))
        } else {
            let value = line
                .strip_prefix(b"data:")
                .or_else(|| (line == b"data").then_some(&[][..]));
            if let Some(value) = value {
                let value = value.strip_prefix(b" ").unwrap_or(value);
                if self.data.len() + value.len() + 1 > MAX_EVENT_BYTES {
                    return Err(malformed());
                }
                self.data.extend_from_slice(value);
                self.data.push(b'\n');
            }
            None
        };
        self.line.clear();
        Ok(frame)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ErrorCode;

    #[test]
    fn caps_lines_and_accumulated_data() {
        let mut decoder = Decoder::default();
        for _ in 0..MAX_EVENT_BYTES {
            assert!(decoder.push(b'x').unwrap().is_none());
        }
        assert_eq!(
            decoder.push(b'x').unwrap_err().code,
            ErrorCode::MalformedStream
        );

        let mut decoder = Decoder::default();
        for _ in 0..MAX_EVENT_BYTES / 2 {
            for byte in b"data:x\r" {
                assert!(decoder.push(*byte).unwrap().is_none());
            }
        }
        for byte in b"data:x" {
            assert!(decoder.push(*byte).unwrap().is_none());
        }
        assert_eq!(
            decoder.push(b'\r').unwrap_err().code,
            ErrorCode::MalformedStream
        );
    }
}

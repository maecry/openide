//! Incremental parser for server-sent events.

#[derive(Default)]
pub struct SseParser {
    /// Bytes of the current line. Kept raw so a UTF-8 character may span chunks.
    line: Vec<u8>,
}

impl SseParser {
    /// Returns the payload of each `data:` line completed by these bytes, in order. Empty ones say
    /// nothing and are left out.
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<String> {
        let mut payloads = Vec::new();
        for &byte in bytes {
            if byte != b'\n' {
                self.line.push(byte);
                continue;
            }
            let line = String::from_utf8_lossy(&self.line);
            if let Some(data) = line.trim_end_matches('\r').strip_prefix("data:")
                && !data.trim().is_empty()
            {
                payloads.push(data.strip_prefix(' ').unwrap_or(data).to_string());
            }
            self.line.clear();
        }
        payloads
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sse_splits_across_chunks() {
        let mut p = SseParser::default();
        let mut got = p.feed(b"data: {\"a\"");
        got.extend(p.feed(b":1}\n\ndata: [DONE]\n\n"));
        assert_eq!(got, ["{\"a\":1}", "[DONE]"]);
    }

    #[test]
    fn sse_handles_crlf_and_comments() {
        let mut p = SseParser::default();
        assert_eq!(p.feed(b": ping\r\ndata: x\r\n\r\n"), ["x"]);
    }

    #[test]
    fn sse_skips_empty_payloads() {
        let mut p = SseParser::default();
        assert_eq!(p.feed(b"data:\ndata: \r\ndata: x\n"), ["x"]);
    }

    #[test]
    fn sse_keeps_utf8_split_between_chunks() {
        let mut p = SseParser::default();
        let bytes = "data: é\n".as_bytes();
        assert!(p.feed(&bytes[..7]).is_empty());
        assert_eq!(p.feed(&bytes[7..]), ["é"]);
    }
}

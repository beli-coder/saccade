//! Incremental Server-Sent Events decoder for OpenAI-compatible streams.
//!
//! Bytes arrive in arbitrary chunks; events are terminated by a blank line.
//! `data:` payloads are returned once per event, joined with `\n` when an event
//! has several data lines. Comments (`:` lines) and unknown fields are ignored.

#[derive(Default)]
pub struct SseDecoder {
    buf: Vec<u8>,
    data_lines: Vec<String>,
}

impl SseDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed raw bytes and return the data payloads of every event completed.
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<String> {
        self.buf.extend_from_slice(bytes);
        let mut out = Vec::new();
        loop {
            let Some(pos) = self.buf.iter().position(|b| *b == b'\n') else {
                break;
            };
            let mut line = self.buf.drain(..=pos).collect::<Vec<u8>>();
            line.pop(); // '\n'
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            let line = String::from_utf8_lossy(&line).into_owned();
            self.process_line(&line, &mut out);
        }
        out
    }

    /// Flush a final event that was not terminated by a blank line.
    pub fn finish(&mut self) -> Vec<String> {
        let mut out = Vec::new();
        if !self.buf.is_empty() {
            let line = String::from_utf8_lossy(&self.buf).into_owned();
            self.buf.clear();
            self.process_line(line.trim_end_matches('\r'), &mut out);
        }
        self.dispatch(&mut out);
        out
    }

    fn process_line(&mut self, line: &str, out: &mut Vec<String>) {
        if line.is_empty() {
            self.dispatch(out);
            return;
        }
        if line.starts_with(':') {
            return;
        }
        let (field, value) = match line.split_once(':') {
            Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
            None => (line, ""),
        };
        if field == "data" {
            self.data_lines.push(value.to_owned());
        }
        // `event:`, `id:`, `retry:` are not needed for OpenAI-compatible streams.
    }

    fn dispatch(&mut self, out: &mut Vec<String>) {
        if !self.data_lines.is_empty() {
            out.push(self.data_lines.join("\n"));
            self.data_lines.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_event() {
        let mut d = SseDecoder::new();
        let out = d.feed(b"data: hello\n\n");
        assert_eq!(out, vec!["hello".to_string()]);
    }

    #[test]
    fn chunk_boundaries_and_crlf() {
        let mut d = SseDecoder::new();
        assert!(d.feed(b"data: {\"a\":").is_empty());
        let out = d.feed(b"1}\r\n\r\n");
        assert_eq!(out, vec!["{\"a\":1}".to_string()]);
    }

    #[test]
    fn multiple_lines_join() {
        let mut d = SseDecoder::new();
        let out = d.feed(b"data: line1\ndata: line2\n\n");
        assert_eq!(out, vec!["line1\nline2".to_string()]);
    }

    #[test]
    fn comments_and_other_fields_ignored() {
        let mut d = SseDecoder::new();
        let out = d.feed(b": keep-alive\n\nevent: message\nid: 7\ndata: x\n\n");
        assert_eq!(out, vec!["x".to_string()]);
    }

    #[test]
    fn several_events_in_one_chunk() {
        let mut d = SseDecoder::new();
        let out = d.feed(b"data: a\n\ndata: b\n\ndata: [DONE]\n\n");
        assert_eq!(out, vec!["a", "b", "[DONE]"]);
    }

    #[test]
    fn finish_flushes_unterminated_event() {
        let mut d = SseDecoder::new();
        assert!(d.feed(b"data: tail").is_empty());
        assert_eq!(d.finish(), vec!["tail".to_string()]);
    }

    #[test]
    fn utf8_split_across_chunks() {
        let mut d = SseDecoder::new();
        let bytes = "data: héllo\n\n".as_bytes();
        // split in the middle of the two-byte 'é' sequence
        let cut = 8;
        let mut out = d.feed(&bytes[..cut]);
        out.extend(d.feed(&bytes[cut..]));
        assert_eq!(out, vec!["héllo".to_string()]);
    }
}

//! Shared Server-Sent Events (SSE) framing parser for Gemini streaming
//! (`:streamGenerateContent?alt=sse` and Interactions API `stream: true`).

/// A single decoded SSE event frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SseFrame {
    pub event: Option<String>,
    pub data: String,
}

/// Incremental UTF-8 SSE frame parser supporting `\n` and `\r\n` line endings,
/// multi-line `data:` blocks, and multi-byte UTF-8 sequences split across
/// arbitrary transport chunk boundaries.
#[derive(Debug, Default)]
pub(crate) struct SseParser {
    buffer: Vec<u8>,
    current_event: Option<String>,
    data_lines: Vec<String>,
}

impl SseParser {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Push newly received raw transport bytes and return all complete SSE
    /// frames delimited by blank lines. Splitting on ASCII `\n` before UTF-8
    /// decoding ensures multi-byte UTF-8 characters split across chunks are
    /// decoded intact.
    pub(crate) fn push_bytes(&mut self, chunk: &[u8]) -> Vec<SseFrame> {
        self.buffer.extend_from_slice(chunk);
        let mut frames = Vec::new();

        while let Some(newline_pos) = self.buffer.iter().position(|&b| b == b'\n') {
            let mut line_bytes: Vec<u8> = self.buffer.drain(..=newline_pos).collect();
            if line_bytes.last() == Some(&b'\n') {
                line_bytes.pop();
            }
            if line_bytes.last() == Some(&b'\r') {
                line_bytes.pop();
            }
            let line = String::from_utf8_lossy(&line_bytes);
            if let Some(frame) = self.process_line(&line) {
                frames.push(frame);
            }
        }

        frames
    }

    /// Push newly received UTF-8 text and return all complete SSE frames
    /// delimited by blank lines.
    #[cfg(test)]
    pub(crate) fn push(&mut self, chunk: &str) -> Vec<SseFrame> {
        self.push_bytes(chunk.as_bytes())
    }

    /// Flush any pending buffered line/frame when the HTTP body reaches EOF.
    pub(crate) fn finish(&mut self) -> Vec<SseFrame> {
        let mut frames = Vec::new();
        if !self.buffer.is_empty() {
            let mut remaining = std::mem::take(&mut self.buffer);
            if remaining.last() == Some(&b'\r') {
                remaining.pop();
            }
            let line = String::from_utf8_lossy(&remaining);
            if let Some(frame) = self.process_line(&line) {
                frames.push(frame);
            }
        }
        if let Some(frame) = self.flush_frame() {
            frames.push(frame);
        }
        frames
    }

    fn process_line(&mut self, line: &str) -> Option<SseFrame> {
        if line.is_empty() {
            return self.flush_frame();
        }
        if line.starts_with(':') {
            // SSE comment / keep-alive ping.
            return None;
        }
        if let Some(rest) = line.strip_prefix("event:") {
            let ev = rest.trim();
            if !ev.is_empty() {
                self.current_event = Some(ev.to_string());
            }
            return None;
        }
        if let Some(rest) = line.strip_prefix("data:") {
            // Per WHATWG SSE spec, strip a single optional leading space.
            let data = rest.strip_prefix(' ').unwrap_or(rest);
            self.data_lines.push(data.to_string());
        }
        None
    }

    fn flush_frame(&mut self) -> Option<SseFrame> {
        let event = self.current_event.take();
        if self.data_lines.is_empty() {
            return None;
        }
        let data = self.data_lines.join("\n");
        self.data_lines.clear();
        Some(SseFrame { event, data })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_split_chunks_crlf_and_multiline_data() {
        let mut parser = SseParser::new();
        assert!(
            parser
                .push("event: step.delta\r\ndata: {\"a\":1}\r")
                .is_empty()
        );
        let frames = parser.push("\ndata: {\"b\":2}\r\n\r\n: keepalive\n\ndata: hi");
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].event.as_deref(), Some("step.delta"));
        assert_eq!(frames[0].data, "{\"a\":1}\n{\"b\":2}");

        let tail = parser.finish();
        assert_eq!(tail.len(), 1);
        assert_eq!(tail[0].event, None);
        assert_eq!(tail[0].data, "hi");
    }

    #[test]
    fn preserves_multibyte_utf8_split_across_byte_chunks() {
        let mut parser = SseParser::new();
        let raw = "data: {\"text\":\"你好🚀\"}\n\n".as_bytes();
        // Split right inside the 3-byte CJK character and 4-byte emoji.
        let mut frames = Vec::new();
        for byte in raw {
            frames.extend(parser.push_bytes(std::slice::from_ref(byte)));
        }
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].data, "{\"text\":\"你好🚀\"}");
    }
}

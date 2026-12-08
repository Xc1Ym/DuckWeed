//! Minimal Server-Sent Events decoder.
//!
//! Handles chunk boundaries, CRLF, comments, multi-line data fields and event
//! names. The harness only needs the event name and data payload.

/// One decoded SSE event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SseEvent {
    /// Value of the event field, if present.
    pub event: Option<String>,
    /// Concatenated data lines, without the trailing newline.
    pub data: String,
}

/// Incremental SSE decoder.
#[derive(Debug, Default)]
pub struct SseDecoder {
    buffer: Vec<u8>,
    data: String,
    event: Option<String>,
}

impl SseDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed a chunk of bytes; returns all complete events decoded so far.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<SseEvent> {
        self.buffer.extend_from_slice(chunk);
        let mut events = Vec::new();
        while let Some(position) = self.buffer.iter().position(|byte| *byte == b'\n') {
            let mut line: Vec<u8> = self.buffer.drain(..=position).collect();
            line.pop(); // trailing newline
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            self.consume_line(&line, &mut events);
        }
        events
    }

    /// Flush a trailing event that was not terminated by a blank line.
    pub fn finish(&mut self) -> Option<SseEvent> {
        if !self.buffer.is_empty() {
            let mut line = std::mem::take(&mut self.buffer);
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            let mut events = Vec::new();
            self.consume_line(&line, &mut events);
            if let Some(event) = events.into_iter().next() {
                return Some(event);
            }
        }
        self.dispatch()
    }

    fn consume_line(&mut self, line: &[u8], events: &mut Vec<SseEvent>) {
        if line.is_empty() {
            if let Some(event) = self.dispatch() {
                events.push(event);
            }
            return;
        }
        if line[0] == b':' {
            return; // comment / keep-alive
        }
        let line = String::from_utf8_lossy(line);
        let (field, value) = match line.split_once(':') {
            Some((field, value)) => (field, value.strip_prefix(' ').unwrap_or(value)),
            None => (line.as_ref(), ""),
        };
        match field {
            "event" => self.event = Some(value.to_string()),
            "data" => {
                self.data.push_str(value);
                self.data.push('\n');
            }
            _ => {}
        }
    }

    fn dispatch(&mut self) -> Option<SseEvent> {
        let event = self.event.take();
        let data = std::mem::take(&mut self.data);
        let data = data.strip_suffix('\n').unwrap_or(&data).to_string();
        if event.is_none() && data.is_empty() {
            None
        } else {
            Some(SseEvent { event, data })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_all(chunks: &[&[u8]]) -> Vec<SseEvent> {
        let mut decoder = SseDecoder::new();
        let mut events = Vec::new();
        for chunk in chunks {
            events.extend(decoder.push(chunk));
        }
        if let Some(event) = decoder.finish() {
            events.push(event);
        }
        events
    }

    #[test]
    fn parses_data_only_events() {
        let events = decode_all(&[b"data: {\"a\":1}\n\ndata: {\"b\":2}\n\n"]);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].data, "{\"a\":1}");
        assert_eq!(events[1].data, "{\"b\":2}");
        assert!(events[0].event.is_none());
    }

    #[test]
    fn handles_event_names_and_crlf() {
        let events = decode_all(&[b"event: content_block_delta\r\ndata: {\"t\":\"hi\"}\r\n\r\n"]);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event.as_deref(), Some("content_block_delta"));
        assert_eq!(events[0].data, "{\"t\":\"hi\"}");
    }

    #[test]
    fn handles_chunk_boundaries() {
        let chunks: &[&[u8]] = &[b"da", b"ta: hel", b"lo\n\nevent: done\n", b"data: x\n\n"];
        let events = decode_all(chunks);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].data, "hello");
        assert_eq!(events[1].event.as_deref(), Some("done"));
        assert_eq!(events[1].data, "x");
    }

    #[test]
    fn joins_multiline_data() {
        let events = decode_all(&[b"data: line1\ndata: line2\n\n"]);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "line1\nline2");
    }

    #[test]
    fn ignores_comments_and_padding() {
        let events = decode_all(&[b": ping\n\ndata: x\n\n"]);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "x");
    }

    #[test]
    fn finish_flushes_unterminated_event() {
        let mut decoder = SseDecoder::new();
        assert!(decoder.push(b"data: tail").is_empty());
        let event = decoder.finish().expect("event");
        assert_eq!(event.data, "tail");
    }
}

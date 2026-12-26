use bytes::Bytes;
use memchr::memchr2;
use serde::Serialize;
use serde_json::{Value, json};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SseEvent {
    pub event: Option<String>,
    pub data: String,
}

#[derive(Default)]
pub struct SseDecoder {
    buffer: Vec<u8>,
    scan_from: usize,
    seen_frame: bool,
}

impl SseDecoder {
    pub fn push(&mut self, chunk: &[u8]) -> Vec<SseEvent> {
        let mut events = Vec::new();
        self.push_framed(chunk, |_, event| events.extend(event));
        events
    }

    /// Expose the exact bytes for each complete frame, including comments
    /// and separators, while retaining an unfinished tail for the next read.
    /// An empty final read disambiguates a split CRLF from a standalone CR.
    pub(crate) fn push_framed(
        &mut self,
        chunk: &[u8],
        mut emit: impl FnMut(&[u8], Option<SseEvent>),
    ) {
        if self.buffer.is_empty() {
            if chunk.is_empty() {
                return;
            }
            let consumed = scan_sse_events(chunk, 0, false, &mut self.seen_frame, &mut emit);
            if consumed < chunk.len() {
                self.buffer.extend_from_slice(&chunk[consumed..]);
            }
            self.scan_from = self.buffer.len().saturating_sub(3);
            return;
        }
        self.buffer.extend_from_slice(chunk);
        let scan_from = self.scan_from.min(self.buffer.len());
        let consumed = scan_sse_events(
            &self.buffer,
            scan_from,
            chunk.is_empty(),
            &mut self.seen_frame,
            &mut emit,
        );
        if consumed > 0 {
            self.buffer.copy_within(consumed.., 0);
            self.buffer.truncate(self.buffer.len() - consumed);
        }
        self.scan_from = self.buffer.len().saturating_sub(3);
    }

    pub fn remaining(&self) -> &[u8] {
        &self.buffer
    }
}

fn scan_sse_events(
    buf: &[u8],
    scan_from: usize,
    eof: bool,
    seen_frame: &mut bool,
    emit: &mut impl FnMut(&[u8], Option<SseEvent>),
) -> usize {
    let mut event_start = 0;
    let mut cursor = scan_from;
    while cursor < buf.len() {
        let Some(relative_break) = memchr2(b'\n', b'\r', &buf[cursor..]) else {
            break;
        };
        let first_break = cursor + relative_break;
        let second_break_start = first_break + line_break_len(buf, first_break).unwrap_or(1);
        let Some(second_break_len) = line_break_len(buf, second_break_start) else {
            cursor = second_break_start;
            continue;
        };
        let event_end = second_break_start + second_break_len;
        // Keep the final LF with its CR if a CRLF separator straddles reads.
        if !eof && event_end == buf.len() && buf.ends_with(b"\r") {
            break;
        }
        let mut content = &buf[event_start..first_break];
        if !*seen_frame {
            content = content.strip_prefix(b"\xef\xbb\xbf").unwrap_or(content);
            *seen_frame = true;
        }
        emit(&buf[event_start..event_end], parse_event(content));
        event_start = event_end;
        cursor = event_end;
    }
    event_start
}

pub fn encode_event<T: Serialize>(event: &str, data: &T) -> Result<Bytes, serde_json::Error> {
    let mut encoded = Vec::with_capacity(event.len() + 128);
    encoded.extend_from_slice(b"event: ");
    encoded.extend_from_slice(event.as_bytes());
    encoded.extend_from_slice(b"\ndata: ");
    serde_json::to_writer(&mut encoded, data)?;
    encoded.extend_from_slice(b"\n\n");
    Ok(Bytes::from(encoded))
}

pub fn encode_raw_event(event: &str, data: &str) -> Bytes {
    let mut encoded = Vec::with_capacity(event.len() + data.len() + 16);
    encoded.extend_from_slice(b"event: ");
    encoded.extend_from_slice(event.as_bytes());
    // A blank line dispatches the event. Prefix every line, including empty
    // and trailing lines, so the receiver reconstructs the original data.
    for line in data.split('\n') {
        encoded.extend_from_slice(b"\ndata: ");
        encoded.extend_from_slice(line.as_bytes());
    }
    encoded.extend_from_slice(b"\n\n");
    Bytes::from(encoded)
}

pub(crate) fn event_contains_response_metadata(event: &str) -> bool {
    matches!(
        event,
        "response.created"
            | "response.queued"
            | "response.in_progress"
            | "response.completed"
            | "response.failed"
            | "response.incomplete"
    )
}

/// Provider diagnostics can contain the request URL or authentication
/// headers. Do not copy those into a downstream error or the usage ledger.
pub(crate) fn public_stream_message(message: &str) -> &str {
    let lower = message.to_ascii_lowercase();
    // A header can be printed as text, a query parameter, or JSON.
    if [
        "://",
        "authorization",
        "bearer ",
        "api-key",
        "api_key",
        "api key",
        "apikey",
        "cookie",
        "access_token",
        "session_token",
        "password",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
    {
        return "upstream stream error";
    }
    message
}

pub(crate) fn response_failed_payload(
    response_id: Option<String>,
    model: Option<&str>,
    message: impl Into<String>,
    error_type: &str,
) -> Value {
    let error = json!({"message": message.into(), "type": error_type});
    response_failed_payload_with_error(response_id, model, error)
}

pub(crate) fn response_failed_payload_with_error(
    response_id: Option<String>,
    model: Option<&str>,
    error: Value,
) -> Value {
    let mut response = json!({
        "id": response_id.unwrap_or_else(|| format!("resp_{}", uuid::Uuid::new_v4().simple())),
        "object": "response",
        "status": "failed",
        "error": error,
        "output": []
    });
    if let Some(model) = model {
        response["model"] = Value::String(model.to_owned());
    }
    json!({"type": "response.failed", "response": response, "error": error})
}

pub fn drain_events(buffer: &mut Vec<u8>) -> Vec<SseEvent> {
    let mut decoder = SseDecoder {
        buffer: std::mem::take(buffer),
        scan_from: 0,
        seen_frame: false,
    };
    let events = decoder.push(&[]);
    *buffer = decoder.buffer;
    events
}

fn line_break_len(buffer: &[u8], index: usize) -> Option<usize> {
    match buffer.get(index) {
        Some(b'\r') if buffer.get(index + 1) == Some(&b'\n') => Some(2),
        Some(b'\n' | b'\r') => Some(1),
        _ => None,
    }
}

fn parse_event(raw: &[u8]) -> Option<SseEvent> {
    let mut event = None;
    let mut data = String::new();
    let mut has_data = false;
    let mut rest = raw;
    loop {
        let (line, remainder) = match memchr2(b'\n', b'\r', rest) {
            Some(offset) => (
                &rest[..offset],
                &rest[offset + line_break_len(rest, offset).unwrap_or(1)..],
            ),
            None => (rest, &[][..]),
        };
        if line.is_empty() || line.first() == Some(&b':') {
            if remainder.is_empty() {
                break;
            }
            rest = remainder;
            continue;
        }
        if let Some(value) = line.strip_prefix(b"event:") {
            event = Some(ascii_trim_start(value).to_owned());
        } else if let Some(value) = line
            .strip_prefix(b"data:")
            .or_else(|| (line == b"data").then_some(&[][..]))
        {
            if has_data {
                data.push('\n');
            }
            // SSE removes only the single optional space after the colon.
            let value = value.strip_prefix(b" ").unwrap_or(value);
            data.push_str(std::str::from_utf8(value).unwrap_or(""));
            has_data = true;
        }
        if remainder.is_empty() {
            break;
        }
        rest = remainder;
    }
    if !has_data {
        return None;
    }
    // Chat-compatible providers may pad the single-line terminator.
    // Preserve whitespace in actual payloads, including empty data lines.
    if data != "[DONE]" && data.trim_ascii_start() == "[DONE]" && !data.contains('\n') {
        data = "[DONE]".to_owned();
    }
    Some(SseEvent { event, data })
}

fn ascii_trim_start(value: &[u8]) -> &str {
    let mut value = value;
    while value.first().is_some_and(u8::is_ascii_whitespace) {
        value = &value[1..];
    }
    std::str::from_utf8(value).unwrap_or("")
}

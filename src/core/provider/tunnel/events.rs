//! Relay SSE batching only rewrites known, compatible single-delta events.
//! Unrecognized control records are barriers. Only their stream sequence
//! number can change when preceding deltas were merged or split.
use super::BULK;
use axum::body::Body;
use bytes::{Bytes, BytesMut};
use futures_util::{Stream, StreamExt};
use serde_json::Value;
use std::{io, pin::Pin, time::Duration};
use tokio::time::Instant;

// Token-level metadata cannot be concatenated or apportioned by text length.
// Check both Responses fields and nested Chat/Anthropic delta objects.
fn annotated(value: &Value) -> bool {
    match value {
        Value::Object(fields) => fields.iter().any(|(key, field)| {
            if matches!(key.as_str(), "logprobs" | "citations") {
                return match field {
                    Value::Null => false,
                    Value::Array(v) => !v.is_empty(),
                    Value::Object(v) => !v.is_empty(),
                    Value::String(v) => !v.is_empty(),
                    _ => true,
                };
            }
            annotated(field)
        }),
        Value::Array(items) => items.iter().any(annotated),
        _ => false,
    }
}

// Borrow the original field so only its digits change, preserving all
// other JSON lexemes, SSE framing and unknown metadata byte for byte.
#[derive(serde::Deserialize)]
struct Numbered<'a> {
    #[serde(borrow)]
    sequence_number: &'a serde_json::value::RawValue,
}

fn rewrite_sequence(line: &[u8], next: &mut Option<u64>, out: &mut BytesMut) {
    if let Some(data) = line.strip_prefix(b"data:")
        && memchr::memmem::find(data, b"sequence_number").is_some()
        && let Ok(record) = serde_json::from_slice::<Numbered>(data)
        && let Ok(original) = record.sequence_number.get().parse::<u64>()
    {
        let current = next.unwrap_or(original);
        *next = current.checked_add(1);
        if current != original {
            let digits = record.sequence_number.get();
            let start = digits.as_ptr() as usize - line.as_ptr() as usize;
            out.extend_from_slice(&line[..start]);
            out.extend_from_slice(current.to_string().as_bytes());
            out.extend_from_slice(&line[start + digits.len()..]);
            return;
        }
    }
    out.extend_from_slice(line);
}

// Apply after both transformations. HTTP/2 can split a line at any byte or
// pack multiple events into a single chunk, including terminal events.
fn resequence<E>(
    stream: impl Stream<Item = Result<Bytes, E>>,
) -> impl Stream<Item = Result<Bytes, E>> {
    async_stream::stream! {
        tokio::pin!(stream);
        let mut next = None;
        let mut partial = BytesMut::new();
        let mut oversized = false;
        while let Some(item) = stream.next().await {
            let Ok(bytes) = item else {
                if !partial.is_empty() { yield Ok(partial.freeze()); }
                yield item;
                return;
            };
            let mut out = BytesMut::new();
            for line in bytes.split_inclusive(|&byte| byte == b'\n') {
                let complete = line.ends_with(b"\n");
                if oversized || partial.len() + line.len() > BULK {
                    out.extend_from_slice(&partial);
                    partial.clear();
                    out.extend_from_slice(line);
                    oversized = !complete;
                } else if partial.is_empty() && complete {
                    rewrite_sequence(line, &mut next, &mut out);
                } else {
                    partial.extend_from_slice(line);
                    if complete {
                        rewrite_sequence(&partial, &mut next, &mut out);
                        partial.clear();
                    }
                }
            }
            if !out.is_empty() { yield Ok(out.freeze()); }
        }
        if !partial.is_empty() { yield Ok(partial.freeze()); }
    }
}

// Front-load visible progress, then spend fewer relay messages on long
// generations. Tool arguments need only arrive before their closing event.
const START: Duration = Duration::from_secs(2);
const EARLY: Duration = Duration::from_millis(200);
const STEADY: Duration = Duration::from_millis(500);
const HIDDEN: Duration = Duration::from_millis(1500);
// Only animate long text. Four short steps fit inside the early window,
// and incoming data always wins over a scheduled step.
const PACE_MIN: usize = 96;
const STEPS: usize = 4;
const STEP: Duration = Duration::from_millis(35);

struct Delta {
    prefix: String,
    value: Value,
    field: &'static str,
    text: String,
    hidden: bool,
}

fn field(v: &Value) -> Option<(&'static str, bool)> {
    match v["type"].as_str() {
        Some(
            "response.output_text.delta"
            | "response.reasoning_summary_text.delta"
            | "response.reasoning_text.delta",
        ) => Some(("/delta", false)),
        Some(
            "response.function_call_arguments.delta"
            | "response.custom_tool_call_input.delta"
            | "response.reasoning_encrypted_content.delta"
            | "response.encrypted_reasoning.delta",
        ) => Some(("/delta", true)),
        Some("content_block_delta") => match v["delta"]["type"].as_str()? {
            "text_delta" => Some(("/delta/text", false)),
            "thinking_delta" => Some(("/delta/thinking", false)),
            "input_json_delta" => Some(("/delta/partial_json", true)),
            _ => None,
        },
        None if v["choices"].as_array()?.len() == 1
            && v["choices"][0]["finish_reason"].is_null()
            && v["choices"][0]["delta"].as_object()?.len() == 1
            && v["usage"].is_null() =>
        {
            Some(("/choices/0/delta/content", false))
        }
        _ => None,
    }
}

impl Delta {
    fn parse(frame: &[u8]) -> Option<Self> {
        if frame.len() > BULK || !(frame.ends_with(b"\n\n") || frame.ends_with(b"\r\n\r\n")) {
            return None;
        }
        let mut lines = std::str::from_utf8(frame).ok()?.trim_end().lines();
        let mut line = lines.next()?;
        let mut prefix = String::new();
        if line.starts_with("event:") {
            prefix.push_str(line);
            prefix.push('\n');
            line = lines.next()?;
        }
        if lines.next().is_some() {
            return None;
        }
        let mut value: Value = serde_json::from_str(line.strip_prefix("data:")?).ok()?;
        let (field, hidden) = field(&value)?;
        if annotated(&value) {
            return None;
        }
        let Value::String(text) = value.pointer_mut(field)?.take() else {
            return None;
        };
        Some(Self {
            prefix,
            value,
            field,
            text,
            hidden,
        })
    }

    fn compatible(&self, next: &Self) -> bool {
        if self.field != next.field || self.prefix != next.prefix {
            return false;
        }
        // Text was extracted at parse time. Every other field, including
        // future extensions, must agree except for integer sequence numbers.
        let (Some(a), Some(b)) = (self.value.as_object(), next.value.as_object()) else {
            return false;
        };
        a.len() == b.len()
            && a.iter().all(|(key, value)| {
                b.get(key).is_some_and(|other| {
                    value == other || (key == "sequence_number" && value.is_u64() && other.is_u64())
                })
            })
    }

    fn can_pace(&self) -> bool {
        if self.hidden || self.text.chars().take(PACE_MIN + 1).count() <= PACE_MIN {
            return false;
        }
        // Unknown per-event fields may describe the entire text span. Keep
        // them on a single event instead of duplicating them during playback.
        let safe = |value: &Value| {
            value.as_object().is_none_or(|fields| {
                fields.keys().all(|key| {
                    matches!(
                        key.as_str(),
                        "type"
                            | "sequence_number"
                            | "item_id"
                            | "output_index"
                            | "content_index"
                            | "summary_index"
                            | "delta"
                            | "text"
                            | "thinking"
                            | "index"
                            | "choices"
                            | "id"
                            | "object"
                            | "model"
                            | "created"
                            | "finish_reason"
                            | "system_fingerprint"
                            | "usage"
                            | "logprobs"
                            | "citations"
                    )
                })
            })
        };
        safe(&self.value) && safe(&self.value["delta"]) && safe(&self.value["choices"][0])
    }

    fn render(&mut self, text: String) -> Bytes {
        if let Some(target) = self.value.pointer_mut(self.field) {
            *target = Value::String(text);
        }
        Bytes::from(format!("{}data: {}\n\n", self.prefix, self.value))
    }

    fn finish(mut self) -> Bytes {
        let text = std::mem::take(&mut self.text);
        self.render(text)
    }
}

struct Batch {
    start: Instant,
    first: bool,
    visible: bool,
    deadline: Instant,
    pending: Option<Delta>,
    buffered: usize,
}
impl Batch {
    fn take(&mut self) -> Option<Bytes> {
        self.buffered = 0;
        self.pending.take().map(Delta::finish)
    }
    fn push(&mut self, frame: Bytes, at: Instant) -> [Option<Bytes>; 2] {
        if frame.iter().all(|b| b.is_ascii_whitespace() || *b == b':') {
            return [None, None];
        }
        let first = std::mem::take(&mut self.first);
        let Some(delta) = Delta::parse(&frame) else {
            return [self.take(), Some(frame)];
        };
        let immediate = first || (!delta.hidden && !self.visible);
        self.visible |= !delta.hidden;
        if immediate {
            return [self.take(), Some(frame)];
        }
        if let Some(current) = &mut self.pending
            && current.compatible(&delta)
            && self.buffered + frame.len() <= BULK
        {
            current.text.push_str(&delta.text);
            self.buffered += frame.len();
            return [None, None];
        }
        let previous = self.take();
        self.deadline = at
            + if delta.hidden {
                HIDDEN
            } else if at - self.start < START {
                EARLY
            } else {
                STEADY
            };
        self.buffered = frame.len();
        self.pending = Some(delta);
        [previous, None]
    }
}

pub(crate) fn batch(body: Body) -> Body {
    let mut incoming = body.into_data_stream();
    let start = Instant::now();
    let mut batch = Batch {
        start,
        first: true,
        visible: false,
        deadline: start,
        pending: None,
        buffered: 0,
    };
    let output = async_stream::stream! {
        let mut frame=BytesMut::new();
        let mut at=start;
        loop {
            let item=tokio::select! {
                biased;
                _=tokio::time::sleep_until(batch.deadline), if batch.pending.is_some()=>{
                    if let Some(bytes)=batch.take(){yield Ok(bytes);}
                    continue;
                }
                item=incoming.next()=>item,
            };
            let Some(Ok(mut bytes))=item else {
                if let Some(bytes)=batch.take(){yield Ok(bytes);}
                if !frame.is_empty(){yield Ok(frame.freeze());}
                if let Some(Err(error))=item {yield Err(error);}
                break;
            };
            while !bytes.is_empty() {
                if frame.is_empty(){at=Instant::now();}
                let n=memchr::memchr(b'\n',&bytes).map_or(bytes.len(),|i|i+1);
                if frame.len()+n>BULK {
                    // Oversized or unterminated event: preserve bytes and
                    // stream the tail verbatim without accumulating a line.
                    if let Some(bytes)=batch.take(){yield Ok(bytes);}
                    if !frame.is_empty(){yield Ok(frame.freeze());}
                    yield Ok(bytes);
                    while let Some(item)=incoming.next().await {yield item;}
                    return;
                }
                frame.extend_from_slice(&bytes.split_to(n));
                if frame.ends_with(b"\n\n") || frame.ends_with(b"\r\n\r\n") {
                    for ready in batch.push(frame.split().freeze(),at).into_iter().flatten() {
                        yield Ok(ready);
                    }
                }
                if (batch.buffered>=BULK || Instant::now()>=batch.deadline)
                    && let Some(ready)=batch.take() {yield Ok(ready);}
            }
        }
    };
    Body::from_stream(resequence(output))
}

pub(super) fn pace(
    mut stream: Pin<Box<dyn Stream<Item = io::Result<Bytes>> + Send>>,
) -> reqwest::Body {
    let output = async_stream::stream! {
        let mut item=stream.next().await;
        while let Some(next)=item {
            let Ok(bytes)=next else {yield next;break};
            let Some(mut delta) = Delta::parse(&bytes).filter(Delta::can_pace) else {
                yield Ok(bytes);
                item=stream.next().await;
                continue;
            };
            let mut rest=std::mem::take(&mut delta.text);
            item=None;
            for remaining in (2..=STEPS).rev() {
                let mut end=rest.len()/remaining;
                while !rest.is_char_boundary(end) {end+=1;}
                let tail=rest.split_off(end);
                yield Ok(delta.render(rest));
                rest=tail;
                tokio::select! {
                    biased;
                    next=stream.next()=> {
                        yield Ok(delta.render(std::mem::take(&mut rest)));
                        item=next;
                        break;
                    }
                    _=tokio::time::sleep(STEP)=>(),
                }
            }
            if !rest.is_empty() {
                yield Ok(delta.render(rest));
                item=stream.next().await;
            }
        }
    };
    reqwest::Body::wrap_stream(resequence(output))
}

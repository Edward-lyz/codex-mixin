//! Private H2 metadata. Only the JSON representation becomes dictionary
//! material. Authentication remains a header and scopes each history entry.
use super::{FRAME, Live, events};
use anyhow::ensure;
use axum::{
    body::{Body, to_bytes},
    extract::Request,
    http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header},
    response::{IntoResponse, Response},
};
use bytes::Bytes;
use futures_util::TryStreamExt;
use hyper::body::{Body as _, Incoming};
use ring::digest::{SHA256, digest};
use std::{
    collections::VecDeque,
    io::{self, Read, Write},
    sync::{Arc, Mutex},
    time::Duration,
};

const ENCODING: &str = "x-mixin-body-enc";
const BASE: &str = "x-mixin-body-base";
const ID: &str = "x-mixin-body-id";
const ACK: &str = "x-mixin-base-ack";
const MISS: &str = "x-mixin-delta-miss";
pub(crate) const RESPONSE: &str = "x-mixin-resp-enc";
// Avoid zstd setup on tiny requests. Stream oversized requests unchanged.
const MIN: usize = 1024;
const MAX: usize = 16 * FRAME;
// Bound both decoded bytes and zstd's history window at 32 MiB.
const WINDOW_LOG: u32 = 25;
// An 8 MiB match window covers a 4 MiB base and a same-sized successor.
const PREFIX_WINDOW_LOG: u32 = 23;
// One TLS record of scratch space avoids preallocating the inflation cap.
const DECODE_CHUNK: usize = 16 * 1024;
const INFLATED: usize = 1 << WINDOW_LOG;
// One connection multiplexes interleaved agents. Keep a small working set
// and always bound it by bytes: two maximum-size reference bodies in total.
// Sixteen entries cover short parallel threads without an unbounded index.
const ENTRIES: usize = 16;
const MAX_BASE: usize = 4 * FRAME;
const RETAIN: usize = 2 * MAX_BASE;
// Level one favors small CPUs. Move large work off the async runtime at
// the same threshold used by upstream JSON serialization.
const LEVEL: i32 = 1;
const BLOCKING: usize = 64 * 1024;

#[derive(Clone)]
struct Entry {
    scope: String,
    id: HeaderValue,
    bytes: Bytes,
}

#[derive(Clone, Default)]
pub(crate) struct History(Arc<Mutex<VecDeque<Entry>>>);

fn dictionary_scope(owner: &str, path: &str, headers: &HeaderMap) -> String {
    // A child can share its parent's upstream affinity, but its request
    // history belongs to the child. Use the opaque thread ID in preference
    // to the affinity key. These hints never select a grant or an account.
    let thread = headers
        .get("thread-id")
        .or_else(|| headers.get(crate::provider::SESSION_HEADER))
        .or_else(|| headers.get(crate::provider::SESSION_HEADER_ALIAS));
    let tag = thread
        .map(|value| super::fingerprint(value.as_bytes()))
        .unwrap_or_default();
    format!("{owner}:{path}:{tag}")
}

impl History {
    fn find(&self, scope: &str, id: Option<&HeaderValue>) -> Option<Entry> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .find(|v| v.scope == scope && id.is_none_or(|key| *key == v.id))
            .cloned()
    }
    fn store(&self, entry: Entry) -> Option<HeaderValue> {
        if entry.bytes.len() > MAX_BASE {
            return None;
        }
        let mut cache = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Keep the prior acknowledged revision for in-flight sends. Discard
        // older revisions before evicting a different thread's latest base.
        let mut kept_previous = false;
        cache.retain(|v| {
            if v.scope != entry.scope {
                return true;
            }
            if kept_previous || v.id == entry.id {
                return false;
            }
            kept_previous = true;
            true
        });
        while cache.len() >= ENTRIES
            || cache.iter().map(|v| v.bytes.len()).sum::<usize>() + entry.bytes.len() > RETAIN
        {
            let stale = (0..cache.len()).rev().find(|&i| {
                cache[i].scope == entry.scope
                    || cache
                        .iter()
                        .take(i)
                        .any(|newer| newer.scope == cache[i].scope)
            });
            if let Some(index) = stale {
                cache.remove(index);
            } else {
                cache.pop_back();
            }
        }
        let id = entry.id.clone();
        cache.push_front(entry);
        Some(id)
    }
}

fn content_id(raw: &[u8]) -> io::Result<HeaderValue> {
    // A 64-bit lookup hint encoded as sixteen hex digits. TLS protects
    // integrity and the receiver recomputes it before publishing a base.
    let hash = digest(&SHA256, raw);
    let mut first = [0; size_of::<u64>()];
    first.copy_from_slice(&hash.as_ref()[..size_of::<u64>()]);
    HeaderValue::from_str(&format!("{:016x}", u64::from_be_bytes(first))).map_err(io::Error::other)
}

async fn work<T: Send + 'static>(
    size: usize,
    job: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    if size >= BLOCKING {
        tokio::task::spawn_blocking(job)
            .await
            .map_err(io::Error::other)?
    } else {
        job()
    }
}

async fn encode(
    raw: Bytes,
    base: Option<Entry>,
    headers: &mut HeaderMap,
) -> anyhow::Result<(reqwest::Body, Option<HeaderValue>)> {
    let size = raw.len().max(base.as_ref().map_or(0, |v| v.bytes.len()));
    let (encoded, id, previous) = work(size, move || {
        let compressed = if let Some(v) = &base {
            // Last turn's JSON is raw prefix material, never a trained dictionary.
            let mut compressor =
                zstd::stream::write::Encoder::with_ref_prefix(Vec::new(), LEVEL, &v.bytes)?;
            // Level one's fast table indexes only a suffix of large prefixes.
            // LDM indexes the full turn; keep its window bounded explicitly.
            compressor.long_distance_matching(true)?;
            compressor.window_log(PREFIX_WINDOW_LOG)?;
            compressor.write_all(&raw)?;
            compressor.finish()?
        } else {
            zstd::bulk::compress(&raw, LEVEL)?
        };
        if compressed.len() >= raw.len() {
            return Ok((raw, None, None));
        }
        Ok((
            Bytes::from(compressed),
            Some(content_id(&raw)?),
            base.map(|v| v.id),
        ))
    })
    .await?;
    if let Some(id) = &id {
        let encoding = if let Some(previous) = previous {
            headers.insert(BASE, previous);
            "zstd-prefix"
        } else {
            "zstd"
        };
        headers.insert(ENCODING, HeaderValue::from_static(encoding));
        headers.insert(ID, id.clone());
        headers.remove(header::CONTENT_LENGTH);
    }
    Ok((encoded.into(), id))
}

async fn transmit(
    live: &mut Live,
    uri: &Uri,
    method: &Method,
    headers: HeaderMap,
    body: reqwest::Body,
) -> anyhow::Result<hyper::Response<Incoming>> {
    let mut inner = hyper::Request::builder()
        .method(method)
        .uri(uri.clone())
        .version(hyper::Version::HTTP_2)
        .body(body)?;
    *inner.headers_mut() = headers;
    live.sender.ready().await?;
    Ok(live.sender.send_request(inner).await?)
}

pub(super) async fn send(
    mut live: Live,
    uri: Uri,
    mut request: reqwest::Request,
) -> anyhow::Result<hyper::Response<Incoming>> {
    let mut headers = std::mem::take(request.headers_mut());
    headers.remove(header::HOST);
    headers.remove(header::ACCEPT_ENCODING);
    for name in [ENCODING, BASE, ID, ACK, MISS, super::REV] {
        headers.remove(name);
    }
    headers.insert(RESPONSE, HeaderValue::from_static("zstd"));
    let body = request
        .body_mut()
        .take()
        .unwrap_or_else(|| reqwest::Body::from(Bytes::new()));
    let len = body.size_hint().exact().or_else(|| {
        headers
            .get(header::CONTENT_LENGTH)?
            .to_str()
            .ok()?
            .parse()
            .ok()
    });
    if request.method() != Method::POST
        || !len.is_some_and(|n| (MIN as u64..=MAX as u64).contains(&n))
    {
        return transmit(&mut live, &uri, request.method(), headers, body).await;
    }
    let raw = to_bytes(Body::new(body), MAX).await?;
    let grant = headers
        .get(header::AUTHORIZATION)
        .map_or(&[][..], HeaderValue::as_bytes);
    let scope = dictionary_scope(&super::fingerprint(grant), uri.path(), &headers);
    let mut base = live.history.find(&scope, None);
    loop {
        let mut fields = headers.clone();
        let (body, id) = encode(raw.clone(), base.take(), &mut fields).await?;
        let prefix = fields.contains_key(BASE);
        let mut response = transmit(&mut live, &uri, request.method(), fields, body).await?;
        let miss = response.headers_mut().remove(MISS);
        if prefix
            && response.status() == StatusCode::PRECONDITION_REQUIRED
            && miss.is_some_and(|v| v == "1")
        {
            // A cache miss occurs before dispatch. Only this authenticated
            // signal permits one replay; base.take() forces plain zstd.
            tracing::debug!("relay dictionary evicted; retrying without prefix");
            continue;
        }
        if let Some(id) = id
            && response.headers_mut().remove(ACK).as_ref() == Some(&id)
        {
            live.history.store(Entry {
                scope,
                id,
                bytes: raw,
            });
        }
        return Ok(response);
    }
}

fn decode_request(data: &[u8], base: Option<&Entry>) -> io::Result<Bytes> {
    let mut decoder = match base {
        Some(v) => zstd::stream::read::Decoder::with_ref_prefix(data, &v.bytes)?,
        None => zstd::stream::read::Decoder::with_buffer(data)?,
    };
    decoder.window_log_max(WINDOW_LOG)?;
    // Estimate a modest 4:1 expansion and reserve at most one H2 frame.
    let mut bytes = Vec::with_capacity((data.len() * 4).min(super::BULK));
    let mut chunk = [0; DECODE_CHUNK];
    loop {
        let n = decoder.read(&mut chunk)?;
        if n == 0 {
            return Ok(Bytes::from(bytes.into_boxed_slice()));
        }
        if n > INFLATED - bytes.len() {
            return Err(io::Error::other("oversized relay request"));
        }
        bytes.extend_from_slice(&chunk[..n]);
    }
}

// Installed only by the encrypted ingress. Decode after device admission,
// before the authorization middleware strips the private H2 metadata.
impl History {
    pub(crate) async fn decode(
        &self,
        request: &mut Request,
        device: &str,
    ) -> Result<Option<HeaderValue>, StatusCode> {
        let Some(encoding) = request.headers().get(ENCODING) else {
            return Ok(None);
        };
        if request.method() != Method::POST {
            return Err(StatusCode::BAD_REQUEST);
        }
        let scope = dictionary_scope(device, request.uri().path(), request.headers());
        let id = request
            .headers()
            .get(ID)
            .cloned()
            .ok_or(StatusCode::BAD_REQUEST)?;
        let base = match encoding.as_bytes() {
            b"zstd-prefix" => {
                let key = request.headers().get(BASE).ok_or(StatusCode::BAD_REQUEST)?;
                Some(
                    self.find(&scope, Some(key))
                        .ok_or(StatusCode::PRECONDITION_REQUIRED)?,
                )
            }
            b"zstd" => None,
            _ => return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE),
        };
        let data = to_bytes(std::mem::replace(request.body_mut(), Body::empty()), MAX)
            .await
            .map_err(|_| StatusCode::PAYLOAD_TOO_LARGE)?;
        // Decoded size is untrusted even for a tiny compressed request.
        let (bytes, computed) = work(INFLATED, move || {
            let bytes = decode_request(&data, base.as_ref())?;
            Ok((bytes.clone(), content_id(&bytes)?))
        })
        .await
        .map_err(|_| StatusCode::BAD_REQUEST)?;
        if computed != id {
            return Err(StatusCode::BAD_REQUEST);
        }
        *request.body_mut() = Body::from(bytes.clone());
        Ok(self.store(Entry { scope, id, bytes }))
    }
}

#[derive(Clone, Default)]
pub(crate) struct Stamp {
    pub(crate) ack: Option<HeaderValue>,
    pub(crate) revision: Option<HeaderValue>,
    pub(crate) missed: bool,
}

pub(crate) fn wrap(mut response: Response, compress: bool) -> Response {
    let headers = response.headers_mut();
    for key in [ACK, MISS, RESPONSE, super::REV] {
        headers.remove(key);
    }
    if let Some(stamp) = response.extensions_mut().remove::<Stamp>() {
        if stamp.missed {
            return (StatusCode::PRECONDITION_REQUIRED, [(MISS, "1")]).into_response();
        }
        if let Some(ack) = stamp.ack {
            response.headers_mut().insert(ACK, ack);
        }
        if let Some(rev) = stamp.revision {
            response.headers_mut().insert(super::REV, rev);
        }
    }
    let sse = is_sse(response.headers());
    let body = response.body().size_hint();
    let compress = compress
        && !response.headers().contains_key(header::CONTENT_ENCODING)
        && !matches!(
            response.status(),
            StatusCode::NOT_MODIFIED | StatusCode::NO_CONTENT
        )
        && (sse || body.upper().is_none_or(|n| n >= MIN as u64));
    if !sse && !compress {
        return response;
    }
    response.headers_mut().remove(header::CONTENT_LENGTH);
    if compress {
        response
            .headers_mut()
            .insert(RESPONSE, HeaderValue::from_static("zstd"));
    }
    response.map(|body| {
        let body = if sse { events::batch(body) } else { body };
        if compress {
            compress_stream(body)
        } else {
            body
        }
    })
}

fn is_sse(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .is_some_and(|v| v.as_bytes().starts_with(b"text/event-stream"))
}

fn compress_stream(body: Body) -> Body {
    let mut input = body.into_data_stream().map_err(io::Error::other);
    let stream = async_stream::try_stream! {
        let mut encoder=zstd::stream::write::Encoder::new(Vec::new(),LEVEL)?;
        while let Some(bytes)=input.try_next().await? {
            for start in (0..bytes.len()).step_by(super::BULK) {
                let data=bytes.slice(start..(start+super::BULK).min(bytes.len()));
                encoder=work(data.len(),move|| {
                    encoder.write_all(&data)?;
                    encoder.flush()?;
                    Ok(encoder)
                }).await?;
                let output=std::mem::take(encoder.get_mut());
                if !output.is_empty() {yield Bytes::from(output);}
            }
        }
        yield Bytes::from(encoder.finish()?);
    };
    let stream: std::pin::Pin<Box<dyn futures_util::Stream<Item = io::Result<Bytes>> + Send>> =
        Box::pin(stream);
    Body::from_stream(stream)
}

fn inflate(
    decoder: &mut zstd::stream::raw::Decoder<'_>,
    mut data: &[u8],
) -> io::Result<(Bytes, bool)> {
    use zstd::stream::raw::Operation;
    let mut output = Vec::new();
    let mut scratch = [0u8; DECODE_CHUNK];
    loop {
        let step = decoder.run_on_buffers(data, &mut scratch)?;
        if step.bytes_written > INFLATED - output.len() {
            return Err(io::Error::other("invalid relay expansion"));
        }
        // Cap the final growth instead of letting Vec double past the limit.
        let spare = output.capacity() - output.len();
        if output.capacity() > INFLATED / 2 && step.bytes_written > spare {
            output
                .try_reserve_exact(INFLATED - output.len())
                .map_err(io::Error::other)?;
        }
        output.extend_from_slice(&scratch[..step.bytes_written]);
        data = &data[step.bytes_read..];
        if step.remaining == 0 || (data.is_empty() && step.bytes_written < DECODE_CHUNK) {
            if !data.is_empty() {
                return Err(io::Error::other("trailing relay data"));
            }
            return Ok((output.into(), step.remaining == 0));
        }
        if step.bytes_written + step.bytes_read == 0 {
            return Err(io::Error::other("invalid relay expansion"));
        }
    }
}

pub(super) fn receive(
    mut parts: axum::http::response::Parts,
    body: Body,
    timeout: Duration,
) -> anyhow::Result<reqwest::Response> {
    let sse = is_sse(&parts.headers);
    let mut decoder = if let Some(value) = parts.headers.remove(RESPONSE) {
        ensure!(value == "zstd", "unknown relay compression");
        parts.headers.remove(header::CONTENT_LENGTH);
        let mut decoder = zstd::stream::raw::Decoder::new()?;
        decoder.set_parameter(zstd::zstd_safe::DParameter::WindowLogMax(WINDOW_LOG))?;
        Some(decoder)
    } else {
        None
    };
    let mut input = body.into_data_stream().map_err(io::Error::other);
    let stream = async_stream::try_stream! {
        let mut finished=decoder.is_none();
        while let Some(mut bytes)=tokio::time::timeout(timeout,input.try_next()).await.map_err(io::Error::other)?? {
            if bytes.is_empty(){continue;}
            if let Some(mut state)=decoder.take() {
                if finished {Err(io::Error::other("trailing relay frame"))?;}
                (state,bytes,finished)=work(INFLATED,move||{
                    let (out,done)=inflate(&mut state,&bytes)?;
                    Ok((state,out,done))
                }).await?;
                decoder=Some(state);
            }
            if !bytes.is_empty(){yield bytes;}
        }
        if !finished {Err(io::Error::other("truncated relay stream"))?;}
    };
    let stream: std::pin::Pin<Box<dyn futures_util::Stream<Item = io::Result<Bytes>> + Send>> =
        Box::pin(stream);
    let body = if sse {
        events::pace(stream)
    } else {
        reqwest::Body::wrap_stream(stream)
    };
    Ok(hyper::Response::from_parts(parts, body).into())
}

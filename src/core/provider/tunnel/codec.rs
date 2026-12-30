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
use futures_util::{StreamExt, TryStreamExt};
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
// Sent by a peer only after it has retained a verified base. Earlier v2
// implementations still understand ordinary zstd and zstd-prefix.
const SPLICE: &str = "x-mixin-splice";
const MISS: &str = "x-mixin-delta-miss";
pub(crate) const RESPONSE: &str = "x-mixin-resp-enc";
// Avoid zstd setup on tiny requests. Stream oversized requests unchanged.
const MIN: usize = 128;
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
// A response encoder has no pledged length. Bound its window to one H2
// bulk frame, and never delay the first visible fragment to fill it.
const STREAM_LEVEL: i32 = 7;
const STREAM_WINDOW_LOG: u32 = 18;
const BLOCKING: usize = 4 * 1024;
// Two big-endian u32 copy lengths, followed by one independent zstd frame.
const SPLICE_HEADER: usize = 2 * size_of::<u32>();

#[derive(Clone)]
struct Entry {
    scope: String,
    id: HeaderValue,
    bytes: Bytes,
    splice: bool,
}

#[derive(Clone, Default)]
pub(crate) struct History(Arc<Mutex<VecDeque<Entry>>>);

pub(crate) fn dictionary_scope(owner: &str, path: &str, headers: &HeaderMap) -> String {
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
    fn find(&self, scope: &str) -> Option<Entry> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .find(|v| v.scope == scope)
            .cloned()
    }

    fn store(&self, entry: Entry) {
        if entry.bytes.len() > MAX_BASE {
            return;
        }
        let mut cache = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // In-flight sends hold their own Bytes reference. The host can
        // restore older revisions from its grant database, so the sender
        // only needs the latest acknowledged base for each thread.
        cache.retain(|v| v.scope != entry.scope);
        while cache.len() >= ENTRIES
            || cache.iter().map(|v| v.bytes.len()).sum::<usize>() + entry.bytes.len() > RETAIN
        {
            cache.pop_back();
        }
        cache.push_front(entry);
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

fn compress_body(data: &[u8]) -> io::Result<Vec<u8>> {
    // Use zstd's strongest search for short edits. For cold history, level
    // 19 was within 0.03% of level 22 at substantially lower CPU cost.
    // Larger inputs get smaller tables to bound concurrent encoder memory.
    let level = if data.len() <= 64 * 1024 {
        22
    } else if data.len() <= FRAME {
        19
    } else {
        9
    };
    zstd::bulk::compress(data, level)
}

// Responses input usually grows in the middle of the serialized request:
// previous items precede the edit, tools and settings follow it. Compare
// bytes, never JSON values, so whitespace, escaping and item order survive.
fn splice_body(base: &[u8], raw: &[u8]) -> io::Result<Option<Vec<u8>>> {
    const BLOCK: usize = 64;
    let prefix = base
        .as_chunks::<BLOCK>()
        .0
        .iter()
        .zip(raw.as_chunks::<BLOCK>().0)
        .take_while(|(left, right)| left == right)
        .count()
        * BLOCK;
    let prefix = prefix
        + base[prefix..]
            .iter()
            .zip(&raw[prefix..])
            .take_while(|(left, right)| left == right)
            .count();
    let suffix = base[prefix..]
        .rchunks_exact(BLOCK)
        .zip(raw[prefix..].rchunks_exact(BLOCK))
        .take_while(|(left, right)| left == right)
        .count()
        * BLOCK;
    let suffix = suffix
        + base[prefix..base.len() - suffix]
            .iter()
            .rev()
            .zip(raw[prefix..raw.len() - suffix].iter().rev())
            .take_while(|(left, right)| left == right)
            .count();
    // A small edge match can hide a large matching interior. In that case
    // zstd's long-distance matcher is a better delta engine.
    if prefix + suffix < raw.len() / 2 {
        return Ok(None);
    }
    let diff = compress_body(&raw[prefix..raw.len() - suffix])?;
    let mut encoded = Vec::with_capacity(SPLICE_HEADER + diff.len());
    encoded.extend_from_slice(&(prefix as u32).to_be_bytes());
    encoded.extend_from_slice(&(suffix as u32).to_be_bytes());
    encoded.extend_from_slice(&diff);
    Ok(Some(encoded))
}

async fn encode(
    raw: Bytes,
    base: Option<Entry>,
    headers: &mut HeaderMap,
) -> anyhow::Result<(Bytes, Option<HeaderValue>)> {
    let size = raw.len().max(base.as_ref().map_or(0, |v| v.bytes.len()));
    let (encoded, id, previous, encoding) = work(size, move || {
        let (compressed, encoding) = if let Some(v) = &base
            && v.splice
            && let Some(delta) = splice_body(&v.bytes, &raw)?
        {
            (delta, "zstd-splice")
        } else if let Some(v) = &base {
            // Last turn's JSON is raw prefix material, never a trained dictionary.
            let mut compressor =
                zstd::stream::write::Encoder::with_ref_prefix(Vec::new(), STREAM_LEVEL, &v.bytes)?;
            // LDM indexes the full turn; keep its window bounded explicitly.
            compressor.long_distance_matching(true)?;
            compressor.window_log(PREFIX_WINDOW_LOG)?;
            compressor.write_all(&raw)?;
            (compressor.finish()?, "zstd-prefix")
        } else {
            (compress_body(&raw)?, "zstd")
        };
        if compressed.len() >= raw.len() {
            return Ok((raw, None, None, encoding));
        }
        Ok((
            Bytes::from(compressed),
            Some(content_id(&raw)?),
            base.map(|v| v.id),
            encoding,
        ))
    })
    .await?;
    if let Some(id) = &id {
        if let Some(previous) = previous {
            headers.insert(BASE, previous);
        }
        headers.insert(ENCODING, HeaderValue::from_static(encoding));
        headers.insert(ID, id.clone());
        headers.remove(header::CONTENT_LENGTH);
    }
    Ok((encoded, id))
}

// Direct HTTP starts with normal JSON. Only a matching digest from a Mixin
// host enables the extension for this exact origin, credential and thread.
pub(crate) fn direct_scope(request: &reqwest::Request, thread: Option<&str>) -> Option<String> {
    let url = request.url();
    if request.method() != Method::POST
        || super::is_tunnel(url.as_str())
        || !url.path().ends_with("/v1/responses")
    {
        return None;
    }
    let grant = crate::gateway_access::bearer_token(request.headers())?;
    let key = format!(
        "{}:{}",
        super::fingerprint(grant.as_bytes()),
        super::fingerprint(url.as_str().as_bytes())
    );
    Some(dictionary_scope(
        &key,
        thread.unwrap_or_default(),
        request.headers(),
    ))
}

impl History {
    pub(crate) fn supports_splice(&self, scope: &str) -> bool {
        self.find(scope).is_some_and(|e| e.splice)
    }

    pub(crate) async fn direct_body(
        &self,
        scope: &str,
        raw: Bytes,
        headers: &mut HeaderMap,
    ) -> anyhow::Result<Option<Bytes>> {
        let Some(base) = self.find(scope).filter(|e| e.splice) else {
            return Ok(None);
        };
        let (bytes, id) = encode(raw, Some(base), headers).await?;
        if id.is_none() {
            return Ok(None);
        }
        headers.insert(RESPONSE, HeaderValue::from_static("zstd"));
        headers.insert(
            header::ACCEPT_ENCODING,
            HeaderValue::from_static("identity"),
        );
        Ok(Some(bytes))
    }

    pub(crate) async fn remember_direct(
        &self,
        scope: String,
        raw: Bytes,
        headers: &mut HeaderMap,
    ) -> anyhow::Result<()> {
        let Some(id) = headers.remove(ACK) else {
            return Ok(());
        };
        if !headers.remove(SPLICE).is_some_and(|v| v == "1") || raw.len() > MAX_BASE {
            return Ok(());
        }
        let bytes = raw.clone();
        if work(raw.len(), move || content_id(&raw)).await? == id {
            self.store(Entry {
                scope,
                id,
                bytes,
                splice: true,
            });
        }
        Ok(())
    }
}

pub(crate) fn is_miss(response: &reqwest::Response) -> bool {
    response.status() == StatusCode::PRECONDITION_REQUIRED
        && response
            .headers()
            .get(MISS)
            .is_some_and(|value| value == "1")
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
    for name in [ENCODING, BASE, ID, ACK, SPLICE, MISS, super::REV] {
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
    let mut base = live.history.find(&scope);
    loop {
        let mut fields = headers.clone();
        let (body, id) = encode(raw.clone(), base.take(), &mut fields).await?;
        let prefix = fields.contains_key(BASE);
        let mut response = transmit(&mut live, &uri, request.method(), fields, body.into()).await?;
        let miss = response.headers_mut().remove(MISS);
        let splice = response
            .headers_mut()
            .remove(SPLICE)
            .is_some_and(|v| v == "1");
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
                splice,
            });
        }
        return Ok(response);
    }
}

fn decode_request(data: &[u8], base: Option<&Entry>, splice: bool) -> io::Result<Bytes> {
    let (prefix, suffix, data) = if splice {
        let Some((copies, data)) = data.split_at_checked(SPLICE_HEADER) else {
            return Err(io::Error::other("short relay splice"));
        };
        let mut copies = copies;
        use bytes::Buf;
        let (start, end) = (copies.get_u32() as usize, copies.get_u32() as usize);
        let bytes = &base
            .ok_or_else(|| io::Error::other("missing relay base"))?
            .bytes;
        if start > bytes.len() || end > bytes.len() - start {
            return Err(io::Error::other("invalid relay splice"));
        }
        (&bytes[..start], &bytes[bytes.len() - end..], data)
    } else {
        (&[][..], &[][..], data)
    };
    let mut decoder = match base.filter(|_| !splice) {
        Some(v) => zstd::stream::read::Decoder::with_ref_prefix(data, &v.bytes)?,
        None => zstd::stream::read::Decoder::with_buffer(data)?,
    };
    decoder.window_log_max(WINDOW_LOG)?;
    // Estimate a modest 4:1 expansion and reserve at most one H2 frame.
    let mut bytes =
        Vec::with_capacity(prefix.len() + suffix.len() + (data.len() * 4).min(super::BULK));
    bytes.extend_from_slice(prefix);
    let mut chunk = [0; DECODE_CHUNK];
    loop {
        let n = decoder.read(&mut chunk)?;
        if n == 0 {
            bytes.extend_from_slice(suffix);
            return Ok(Bytes::from(bytes.into_boxed_slice()));
        }
        if n > INFLATED - bytes.len() - suffix.len() {
            return Err(io::Error::other("oversized relay request"));
        }
        bytes.extend_from_slice(&chunk[..n]);
    }
}

/// An authenticated request after reconstruction. Only this plaintext and
/// opaque lookup keys reach the host store, never the authorization headers.
pub(crate) struct Snapshot {
    pub scope: String,
    pub id: HeaderValue,
    pub bytes: Bytes,
}

pub(crate) async fn decode(
    request: &mut Request,
    owner: &str,
    memory_limit: usize,
    lookup: impl FnOnce(&str, &str) -> anyhow::Result<Option<Vec<u8>>> + Send + 'static,
) -> Result<Option<Snapshot>, StatusCode> {
    let encoding = request.headers().get(ENCODING).cloned();
    if request.method() != Method::POST {
        return if encoding.is_none() {
            Ok(None)
        } else {
            Err(StatusCode::BAD_REQUEST)
        };
    }
    let scope = dictionary_scope(owner, request.uri().path(), request.headers());
    let expected = request.headers().get(ID).cloned();
    let mut base_id = None;
    let mut splice = false;
    match encoding.as_ref().map(HeaderValue::as_bytes) {
        None => {
            // Leave large native uploads on their existing streaming path.
            if request.body().size_hint().lower() > memory_limit as u64 {
                return Ok(None);
            }
        }
        Some(b"zstd-prefix" | b"zstd-splice") => {
            splice = encoding.as_ref().is_some_and(|v| v == "zstd-splice");
            base_id = Some(
                request
                    .headers()
                    .get(BASE)
                    .cloned()
                    .ok_or(StatusCode::BAD_REQUEST)?,
            );
        }
        Some(b"zstd") => {}
        Some(_) => return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE),
    }
    if encoding.is_some() && expected.is_none() {
        return Err(StatusCode::BAD_REQUEST);
    }
    // A decompressor may not know the length. Return the sampled prefix
    // and unread stream to the normal spill path as soon as it exceeds the
    // RAM limit. Malformed data is a 400; only actual overflows are 413.
    let mut stream = std::mem::replace(request.body_mut(), Body::empty()).into_data_stream();
    let limit = if encoding.is_some() {
        MAX
    } else {
        memory_limit
    };
    let mut data = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| StatusCode::BAD_REQUEST)?;
        if chunk.len() > limit - data.len() {
            if encoding.is_some() {
                return Err(StatusCode::PAYLOAD_TOO_LARGE);
            }
            let head = futures_util::stream::iter([Ok(Bytes::from(data)), Ok(chunk)]);
            *request.body_mut() = Body::from_stream(head.chain(stream));
            return Ok(None);
        }
        // Match the native parser: an uneven chunk must not double capacity
        // past the spill threshold just before returning the stream.
        if data.len() + chunk.len() > data.capacity() && data.capacity() > limit / 2 {
            data.reserve_exact(limit - data.len());
        }
        data.extend_from_slice(&chunk);
    }
    if data.is_empty() && encoding.is_none() {
        return Ok(None);
    }
    let data = Bytes::from(data);
    let snapshot = tokio::task::spawn_blocking(move || {
        let base = if let Some(id) = base_id {
            let key = id.to_str().map_err(|_| StatusCode::BAD_REQUEST)?;
            if key.len() != 16 || !key.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(StatusCode::BAD_REQUEST);
            }
            let raw = lookup(&scope, key)
                .map_err(|error| {
                    tracing::warn!(%error, "cannot restore encrypted sharing history");
                    StatusCode::PRECONDITION_REQUIRED
                })?
                .ok_or(StatusCode::PRECONDITION_REQUIRED)?;
            Some(Entry {
                scope: scope.clone(),
                id,
                bytes: Bytes::from(raw),
                splice,
            })
        } else {
            None
        };
        let bytes = if encoding.is_some() {
            decode_request(&data, base.as_ref(), splice).map_err(|_| StatusCode::BAD_REQUEST)?
        } else {
            data
        };
        let id = content_id(&bytes).map_err(|_| StatusCode::BAD_REQUEST)?;
        if encoding.is_some() && expected.as_ref() != Some(&id) {
            return Err(StatusCode::BAD_REQUEST);
        }
        Ok(Snapshot { scope, id, bytes })
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)??;
    *request.body_mut() = Body::from(snapshot.bytes.clone());
    request.headers_mut().remove(header::CONTENT_LENGTH);
    for name in [ENCODING, BASE, ID, ACK, SPLICE, MISS] {
        request.headers_mut().remove(name);
    }
    Ok(Some(snapshot))
}

#[derive(Clone)]
pub(crate) struct Tunnel;
#[derive(Clone, Default)]
pub(crate) struct Stamp {
    pub(crate) ack: Option<HeaderValue>,
    pub(crate) revision: Option<HeaderValue>,
    pub(crate) missed: bool,
}

pub(crate) fn stamp(mut response: Response) -> Response {
    let headers = response.headers_mut();
    for key in [ACK, SPLICE, MISS, RESPONSE, super::REV] {
        headers.remove(key);
    }
    if let Some(stamp) = response.extensions_mut().remove::<Stamp>() {
        if stamp.missed {
            return (StatusCode::PRECONDITION_REQUIRED, [(MISS, "1")]).into_response();
        }
        if let Some(ack) = stamp.ack {
            response.headers_mut().insert(ACK, ack);
            response
                .headers_mut()
                .insert(SPLICE, HeaderValue::from_static("1"));
        }
        if let Some(rev) = stamp.revision {
            response.headers_mut().insert(super::REV, rev);
        }
    }
    response
}

pub(crate) fn wrap(response: Response, compress: bool) -> Response {
    let mut response = stamp(response);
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
        let mut encoder=zstd::stream::write::Encoder::new(Vec::new(),STREAM_LEVEL)?;
        encoder.window_log(STREAM_WINDOW_LOG)?;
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

pub(crate) fn receive(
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

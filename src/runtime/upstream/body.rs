use std::io::{Seek, Write};

use bytes::Bytes;
use futures_util::StreamExt;
use reqwest::header::CONTENT_TYPE;
use serde::Serialize;

use crate::error::GatewayError;

const MAX_UPSTREAM_ERROR_BYTES: usize = 64 * 1024;
const MIN_COMPRESS_REQUEST_BYTES: u64 = 64 * 1024;
const INLINE_SERIALIZE_BYTES: usize = 64 * 1024 - 1;
const MEMORY_OUTBOUND_BYTES: usize = 8 * 1024 * 1024;

pub(super) enum JsonBody {
    Memory(Bytes),
    File(tokio::fs::File),
}

pub(super) struct JsonFile {
    pub(super) body: JsonBody,
    pub(super) length: u64,
    pub(super) sha256: Option<String>,
}

pub(super) struct PreparedJson {
    pub(super) raw: JsonFile,
    pub(super) gzip: Option<JsonFile>,
}

struct DigestWriter<W> {
    inner: W,
    digest: Option<ring::digest::Context>,
}

impl<W: Write> Write for DigestWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let written = self.inner.write(bytes)?;
        if let Some(digest) = &mut self.digest {
            digest.update(&bytes[..written]);
        }
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

struct BoundedMemWriter {
    buf: Vec<u8>,
    limit: usize,
    overflowed: bool,
}

impl BoundedMemWriter {
    fn new(limit: usize) -> Self {
        Self {
            buf: Vec::with_capacity(4096),
            limit,
            overflowed: false,
        }
    }
}

impl Write for BoundedMemWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if self.buf.len().saturating_add(bytes.len()) > self.limit {
            self.overflowed = true;
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "inline JSON serialization limit exceeded",
            ));
        }
        self.buf.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

enum SpillTarget {
    Memory(Vec<u8>),
    File(std::io::BufWriter<std::fs::File>),
}

struct SpillWriter {
    target: SpillTarget,
    limit: usize,
}

impl SpillWriter {
    fn new(limit: usize) -> Self {
        Self {
            target: SpillTarget::Memory(Vec::with_capacity(64 * 1024)),
            limit,
        }
    }

    fn spill_to_file(&mut self) -> std::io::Result<()> {
        let SpillTarget::Memory(buf) = &mut self.target else {
            return Ok(());
        };
        let mut buffered = std::io::BufWriter::new(tempfile::tempfile()?);
        buffered.write_all(buf)?;
        *buf = Vec::new();
        self.target = SpillTarget::File(buffered);
        Ok(())
    }
}

impl Write for SpillWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if let SpillTarget::Memory(buf) = &mut self.target {
            if buf.len().saturating_add(bytes.len()) <= self.limit {
                buf.extend_from_slice(bytes);
                return Ok(bytes.len());
            }
            self.spill_to_file()?;
        }
        match &mut self.target {
            SpillTarget::File(file) => file.write(bytes),
            SpillTarget::Memory(_) => Ok(0),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match &mut self.target {
            SpillTarget::Memory(_) => Ok(()),
            SpillTarget::File(file) => file.flush(),
        }
    }
}

fn digest_hex(digest: Option<ring::digest::Context>) -> Option<String> {
    digest.map(|digest| {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let digest = digest.finish();
        let mut hex = String::with_capacity(digest.as_ref().len() * 2);
        for byte in digest.as_ref() {
            hex.push(char::from(HEX[usize::from(*byte >> 4)]));
            hex.push(char::from(HEX[usize::from(*byte & 0x0f)]));
        }
        hex
    })
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    ctx.update(bytes);
    digest_hex(Some(ctx)).unwrap_or_default()
}

fn finish_json_file(mut writer: DigestWriter<std::fs::File>) -> anyhow::Result<JsonFile> {
    writer.flush()?;
    let length = writer.inner.metadata()?.len();
    writer.inner.rewind()?;
    Ok(JsonFile {
        body: JsonBody::File(tokio::fs::File::from_std(writer.inner)),
        length,
        sha256: digest_hex(writer.digest),
    })
}

fn finish_json_memory(bytes: Vec<u8>, digest: Option<ring::digest::Context>) -> JsonFile {
    let length = bytes.len() as u64;
    JsonFile {
        body: JsonBody::Memory(Bytes::from(bytes)),
        length,
        sha256: digest_hex(digest),
    }
}

fn compress_memory_json(raw: &[u8], signed: bool) -> anyhow::Result<Option<JsonFile>> {
    let compressed = DigestWriter {
        inner: Vec::with_capacity(raw.len() / 2),
        digest: signed.then(|| ring::digest::Context::new(&ring::digest::SHA256)),
    };
    let mut encoder = flate2::write::GzEncoder::new(compressed, flate2::Compression::fast());
    encoder.write_all(raw)?;
    let finished = encoder.finish()?;
    if finished.inner.len() >= raw.len() {
        return Ok(None);
    }
    Ok(Some(finish_json_memory(finished.inner, finished.digest)))
}

fn compress_file_json(
    file: &mut std::fs::File,
    length: u64,
    signed: bool,
) -> anyhow::Result<Option<JsonFile>> {
    let compressed = DigestWriter {
        inner: tempfile::tempfile()?,
        digest: signed.then(|| ring::digest::Context::new(&ring::digest::SHA256)),
    };
    // Disk-backed encoding bounds memory even for oversized contexts.
    let mut encoder = flate2::write::GzEncoder::new(compressed, flate2::Compression::fast());
    std::io::copy(file, &mut encoder)?;
    let compressed = finish_json_file(encoder.finish()?)?;
    Ok((compressed.length < length).then_some(compressed))
}

fn try_prepare_inline<T: Serialize>(
    value: &T,
    signed: bool,
) -> Result<Option<PreparedJson>, GatewayError> {
    let mut writer = BoundedMemWriter::new(INLINE_SERIALIZE_BYTES);
    match serde_json::to_writer(&mut writer, value) {
        Ok(()) => {
            let length = writer.buf.len() as u64;
            let sha256 = signed.then(|| sha256_hex(&writer.buf));
            Ok(Some(PreparedJson {
                raw: JsonFile {
                    body: JsonBody::Memory(Bytes::from(writer.buf)),
                    length,
                    sha256,
                },
                gzip: None,
            }))
        }
        Err(_) if writer.overflowed => Ok(None),
        Err(error) => Err(GatewayError::Other(error.into())),
    }
}

pub(super) async fn prepare_json_body<T>(
    value: T,
    compress: bool,
    signed: bool,
) -> Result<(PreparedJson, T), GatewayError>
where
    T: Serialize + Send + 'static,
{
    // Bodies below MIN_COMPRESS_REQUEST_BYTES never compress and never spill,
    // so serialize them inline without blocking-pool or filesystem overhead.
    if let Some(prepared) = try_prepare_inline(&value, signed)? {
        return Ok((prepared, value));
    }

    tokio::task::spawn_blocking(move || {
        let mut writer = DigestWriter {
            inner: SpillWriter::new(MEMORY_OUTBOUND_BYTES),
            digest: signed.then(|| ring::digest::Context::new(&ring::digest::SHA256)),
        };
        serde_json::to_writer(&mut writer, &value)?;
        writer.flush()?;

        match writer.inner.target {
            SpillTarget::Memory(bytes) => {
                let length = bytes.len() as u64;
                let gzip = if compress && length >= MIN_COMPRESS_REQUEST_BYTES {
                    compress_memory_json(&bytes, signed)?
                } else {
                    None
                };
                Ok::<_, anyhow::Error>((
                    PreparedJson {
                        raw: finish_json_memory(bytes, writer.digest),
                        gzip,
                    },
                    value,
                ))
            }
            SpillTarget::File(buffered) => {
                let mut file = buffered.into_inner()?;
                let length = file.stream_position()?;
                file.rewind()?;
                let gzip = if compress && length >= MIN_COMPRESS_REQUEST_BYTES {
                    compress_file_json(&mut file, length, signed)?
                } else {
                    None
                };
                file.rewind()?;
                let raw = finish_json_file(DigestWriter {
                    inner: file,
                    digest: writer.digest,
                })?;
                Ok::<_, anyhow::Error>((PreparedJson { raw, gzip }, value))
            }
        }
    })
    .await
    .map_err(|error| GatewayError::Other(error.into()))?
    .map_err(GatewayError::Other)
}

pub(crate) async fn read_error_text(response: reqwest::Response) -> Result<String, GatewayError> {
    let mut bytes = Vec::new();
    let mut stream = response.bytes_stream();
    let mut truncated = false;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(GatewayError::Http)?;
        let remaining = MAX_UPSTREAM_ERROR_BYTES.saturating_sub(bytes.len());
        if chunk.len() > remaining {
            bytes.extend_from_slice(&chunk[..remaining]);
            truncated = true;
            break;
        }
        bytes.extend_from_slice(&chunk);
        if bytes.len() == MAX_UPSTREAM_ERROR_BYTES {
            truncated = stream.next().await.is_some();
            break;
        }
    }
    let mut text = String::from_utf8_lossy(&bytes).into_owned();
    if truncated {
        text.push_str(" [truncated]");
    }
    Ok(text)
}

pub(crate) async fn response_error(
    response: reqwest::Response,
    context: impl Into<String>,
) -> Result<GatewayError, GatewayError> {
    let status = response.status();
    let content_type = response.headers().get(CONTENT_TYPE).cloned();
    let retry_at = response
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| {
            value
                .trim()
                .parse::<u64>()
                .ok()
                .and_then(|secs| {
                    std::time::SystemTime::now().checked_add(std::time::Duration::from_secs(secs))
                })
                .or_else(|| {
                    chrono::DateTime::parse_from_rfc2822(value)
                        .ok()
                        .map(Into::into)
                })
        });
    let body = read_error_text(response).await?;
    Ok(GatewayError::UpstreamStatus {
        status,
        body,
        content_type,
        retry_at,
        context: context.into(),
    })
}

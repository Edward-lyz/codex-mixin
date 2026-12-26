use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::PngEncoder;
use image::{ColorType, DynamicImage, GenericImageView, ImageEncoder, ImageReader, Rgb, RgbImage};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::Cursor;
use std::ops::Range;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;

use crate::error::GatewayError;

const MAX_VISION_DIM: u32 = 1568;
const FALLBACK_VISION_DIM: u32 = 768;
const MAX_DECODE_PIXELS: u64 = 50_000_000;
const MAX_CONCURRENT_IMAGE_NORMALIZATIONS: usize = 2;
const MAX_IMAGE_CACHE_ENTRIES: usize = 16;
const MAX_IMAGE_CACHE_BYTES: usize = 4 * 1024 * 1024;
/// Vision images are only reused by the next few turns; keeping them pinned
/// through an idle gateway wastes the largest part of this cache.
const IMAGE_CACHE_TTL: Duration = Duration::from_secs(180);
const TOOL_IMAGE_PLACEHOLDER: &str = "[tool image omitted from replay to preserve prompt cache]";

static IMAGE_NORMALIZATION_PERMITS: Semaphore =
    Semaphore::const_new(MAX_CONCURRENT_IMAGE_NORMALIZATIONS);
static IMAGE_NORMALIZATION_CACHE: OnceLock<Mutex<ImageNormCache>> = OnceLock::new();

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct ImageNormalizationStats {
    pub normalized_images: usize,
    pub omitted_tool_images: usize,
    pub saved_bytes: usize,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum ImageCompressionProfile {
    Primary,
    PayloadFallback,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct ImageCacheKey {
    sha256: [u8; 32],
    media_type: String,
    profile: ImageCompressionProfile,
}

struct ImageCacheEntry {
    normalized: Option<String>,
    bytes: usize,
    last_used: Instant,
}

#[derive(Default)]
struct ImageNormCache {
    entries: HashMap<ImageCacheKey, ImageCacheEntry>,
    total_bytes: usize,
}

impl ImageNormCache {
    fn get(&mut self, key: &ImageCacheKey) -> Option<Option<String>> {
        if self
            .entries
            .get(key)
            .is_some_and(|entry| entry.last_used.elapsed() > IMAGE_CACHE_TTL)
        {
            if let Some(expired) = self.entries.remove(key) {
                self.total_bytes = self.total_bytes.saturating_sub(expired.bytes);
            }
            return None;
        }
        let entry = self.entries.get_mut(key)?;
        entry.last_used = Instant::now();
        Some(entry.normalized.clone())
    }

    fn insert(&mut self, key: ImageCacheKey, normalized: Option<String>) {
        let entry_bytes = normalized.as_ref().map_or(0, String::len) + key.media_type.len() + 64;
        if entry_bytes > MAX_IMAGE_CACHE_BYTES {
            return;
        }
        self.evict_expired();
        if let Some(previous) = self.entries.remove(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(previous.bytes);
        }
        while !self.entries.is_empty()
            && (self.entries.len() >= MAX_IMAGE_CACHE_ENTRIES
                || self.total_bytes.saturating_add(entry_bytes) > MAX_IMAGE_CACHE_BYTES)
        {
            let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some(evicted) = self.entries.remove(&oldest) {
                self.total_bytes = self.total_bytes.saturating_sub(evicted.bytes);
            }
        }
        self.total_bytes = self.total_bytes.saturating_add(entry_bytes);
        self.entries.insert(
            key,
            ImageCacheEntry {
                normalized,
                bytes: entry_bytes,
                last_used: Instant::now(),
            },
        );
    }

    fn evict_expired(&mut self) {
        let now = Instant::now();
        let expired = self
            .entries
            .iter()
            .filter(|(_, entry)| now.duration_since(entry.last_used) > IMAGE_CACHE_TTL)
            .map(|(key, _)| key.clone())
            .collect::<Vec<_>>();
        for key in expired {
            if let Some(entry) = self.entries.remove(&key) {
                self.total_bytes = self.total_bytes.saturating_sub(entry.bytes);
            }
        }
    }
}

fn image_cache() -> &'static Mutex<ImageNormCache> {
    IMAGE_NORMALIZATION_CACHE.get_or_init(|| Mutex::new(ImageNormCache::default()))
}

fn image_cache_key(
    media_type: &str,
    data: &str,
    profile: ImageCompressionProfile,
) -> ImageCacheKey {
    let digest = ring::digest::digest(&ring::digest::SHA256, data.as_bytes());
    let mut sha256 = [0u8; 32];
    sha256.copy_from_slice(digest.as_ref());
    ImageCacheKey {
        sha256,
        media_type: media_type.to_owned(),
        profile,
    }
}

fn lookup_cached_image(
    media_type: &str,
    data: &str,
    profile: ImageCompressionProfile,
) -> Option<Option<String>> {
    let key = image_cache_key(media_type, data, profile);
    image_cache().lock().ok()?.get(&key)
}

fn normalize_cached_data_image(
    media_type: &str,
    data: &str,
    profile: ImageCompressionProfile,
    invalid_base64_message: &'static str,
) -> Result<Option<String>, GatewayError> {
    let key = image_cache_key(media_type, data, profile);
    if let Ok(mut cache) = image_cache().lock()
        && let Some(hit) = cache.get(&key)
    {
        return Ok(hit);
    }
    let raw = match STANDARD.decode(data) {
        Ok(raw) => raw,
        Err(error) => {
            tracing::warn!(%error, "{invalid_base64_message}");
            return Ok(None);
        }
    };
    let normalized = normalize_image_bytes(media_type, &raw, profile)?;
    if let Ok(mut cache) = image_cache().lock() {
        cache.insert(key, normalized.clone());
    }
    Ok(normalized)
}

/// A client requesting original pixels leaves sizing to the destination model.
/// Check before every cache lookup, since the same bytes can also appear at
/// ordinary detail in this request or its payload retry.
fn compressible_image_part(part: &Value) -> bool {
    if part.get("type").and_then(Value::as_str) != Some("input_image") {
        return false;
    }
    let detail = part
        .get("detail")
        .or_else(|| part.get("image_url")?.get("detail"));
    detail.and_then(Value::as_str) != Some("original")
}

fn collect_cached_part_replacements(
    parts: &[Value],
    profile: ImageCompressionProfile,
    item_index: usize,
    is_tool_output: bool,
    replacements: &mut Vec<(usize, usize, bool, String, usize)>,
) -> bool {
    for (part_index, part) in parts.iter().enumerate() {
        if !compressible_image_part(part) {
            continue;
        }
        let Some(image_url) = part.get("image_url").and_then(image_url_str) else {
            continue;
        };
        let Some((media_type, data)) = data_image_url_parts(image_url) else {
            continue;
        };
        let Some(cached) = lookup_cached_image(media_type, data, profile) else {
            return false;
        };
        if let Some(normalized) = cached
            && (!is_tool_output || normalized != image_url)
        {
            let saved = image_url.len().saturating_sub(normalized.len());
            replacements.push((item_index, part_index, is_tool_output, normalized, saved));
        }
    }
    true
}

/// Attempts single-pass inline normalization using only cache hits and
/// marker replacements. Returns `None` if any image misses the cache or key
/// canonicalization is required so CPU-heavy work stays on the blocking pool.
fn try_normalize_provider_images_inline(
    body: &mut Value,
    profile: ImageCompressionProfile,
    canonicalize: bool,
) -> Option<ImageNormalizationStats> {
    if canonicalize && !json_object_order_is_stable() {
        return None;
    }
    let input = body.get("input").and_then(Value::as_array)?;
    let fresh_outputs = trailing_tool_output_run(input);
    let mut replacements = Vec::new();
    let mut stale_tool_indices = Vec::new();
    for (index, item) in input.iter().enumerate() {
        match item.get("type").and_then(Value::as_str) {
            Some("message") => {
                if let Some(parts) = item.get("content").and_then(Value::as_array)
                    && !collect_cached_part_replacements(
                        parts,
                        profile,
                        index,
                        false,
                        &mut replacements,
                    )
                {
                    return None;
                }
            }
            Some("function_call_output" | "custom_tool_call_output") => {
                if !fresh_outputs.contains(&index) {
                    stale_tool_indices.push(index);
                } else if let Some(parts) = item.get("output").and_then(Value::as_array)
                    && !collect_cached_part_replacements(
                        parts,
                        profile,
                        index,
                        true,
                        &mut replacements,
                    )
                {
                    return None;
                }
            }
            _ => {}
        }
    }
    let mut stats = ImageNormalizationStats::default();
    if replacements.is_empty() && stale_tool_indices.is_empty() {
        return Some(stats);
    }
    let input_mut = body.get_mut("input").and_then(Value::as_array_mut)?;
    for index in stale_tool_indices {
        replace_tool_output_images(&mut input_mut[index], &mut stats);
    }
    for (item_index, part_index, is_tool_output, normalized, saved) in replacements {
        let field = if is_tool_output { "output" } else { "content" };
        if let Some(parts) = input_mut[item_index]
            .get_mut(field)
            .and_then(Value::as_array_mut)
            && let Some(part) = parts.get_mut(part_index)
            && let Some(image_url) = part.get_mut("image_url")
        {
            match image_url {
                Value::String(url) => *url = normalized,
                Value::Object(object) => {
                    object.insert("url".to_owned(), Value::String(normalized));
                }
                _ => {}
            }
            stats.normalized_images += 1;
            stats.saved_bytes += saved;
        }
    }
    Some(stats)
}

fn collect_anthropic_cached_hits(
    value: &Value,
    profile: ImageCompressionProfile,
    hits: &mut Vec<Option<String>>,
) -> bool {
    match value {
        Value::Array(items) => items
            .iter()
            .all(|item| collect_anthropic_cached_hits(item, profile, hits)),
        Value::Object(object) => {
            if object.get("type").and_then(Value::as_str) == Some("image")
                && let Some(source) = object.get("source").and_then(Value::as_object)
                && source.get("type").and_then(Value::as_str) == Some("base64")
            {
                let Some(media_type) = source.get("media_type").and_then(Value::as_str) else {
                    return true;
                };
                let Some(data) = source.get("data").and_then(Value::as_str) else {
                    return true;
                };
                let Some(cached) = lookup_cached_image(media_type, data, profile) else {
                    return false;
                };
                hits.push(cached);
                return true;
            }
            object
                .values()
                .all(|nested| collect_anthropic_cached_hits(nested, profile, hits))
        }
        _ => true,
    }
}

fn apply_anthropic_cached_hits(
    value: &mut Value,
    hits: &mut std::vec::IntoIter<Option<String>>,
    stats: &mut ImageNormalizationStats,
) {
    match value {
        Value::Array(items) => {
            for item in items {
                apply_anthropic_cached_hits(item, hits, stats);
            }
        }
        Value::Object(object) => {
            if object.get("type").and_then(Value::as_str) == Some("image")
                && let Some(source) = object.get_mut("source").and_then(Value::as_object_mut)
                && source.get("type").and_then(Value::as_str) == Some("base64")
            {
                let has_media_and_data = source.get("media_type").and_then(Value::as_str).is_some()
                    && source.get("data").and_then(Value::as_str).is_some();
                if has_media_and_data
                    && let Some(Some(normalized)) = hits.next()
                    && let Some((normalized_media_type, normalized_data)) =
                        data_image_url_parts(&normalized)
                {
                    let original_len = source
                        .get("data")
                        .and_then(Value::as_str)
                        .map_or(0, str::len);
                    stats.normalized_images += 1;
                    stats.saved_bytes += original_len.saturating_sub(normalized_data.len());
                    source.insert(
                        "media_type".to_owned(),
                        Value::String(normalized_media_type.to_owned()),
                    );
                    source.insert("data".to_owned(), Value::String(normalized_data.to_owned()));
                }
                return;
            }
            for nested in object.values_mut() {
                apply_anthropic_cached_hits(nested, hits, stats);
            }
        }
        _ => {}
    }
}

/// Attempts cache-only inline Anthropic image normalization without decoding
/// on the async worker. Returns `None` if any image misses the cache.
fn try_normalize_anthropic_images_inline(
    value: &mut Value,
    profile: ImageCompressionProfile,
) -> Option<ImageNormalizationStats> {
    let mut hits = Vec::new();
    if !collect_anthropic_cached_hits(value, profile, &mut hits) {
        return None;
    }
    let mut stats = ImageNormalizationStats::default();
    if hits.iter().any(Option::is_some) {
        apply_anthropic_cached_hits(value, &mut hits.into_iter(), &mut stats);
    }
    Some(stats)
}

pub(crate) async fn normalize_provider_images_blocking(
    mut value: Value,
) -> Result<(Value, ImageNormalizationStats), GatewayError> {
    if value.get("input").and_then(Value::as_array).is_none() && json_object_order_is_stable() {
        return Ok((value, ImageNormalizationStats::default()));
    }
    if let Some(stats) =
        try_normalize_provider_images_inline(&mut value, ImageCompressionProfile::Primary, true)
    {
        return Ok((value, stats));
    }
    run_image_work(move || {
        canonicalize_provider_json(&mut value);
        let stats =
            normalize_provider_images_with_profile(&mut value, ImageCompressionProfile::Primary)?;
        Ok((value, stats))
    })
    .await
}

pub(crate) async fn normalize_provider_images_for_fallback(
    mut value: Value,
) -> Result<(Value, ImageNormalizationStats), GatewayError> {
    if value.get("input").and_then(Value::as_array).is_none() {
        return Ok((value, ImageNormalizationStats::default()));
    }
    if let Some(stats) = try_normalize_provider_images_inline(
        &mut value,
        ImageCompressionProfile::PayloadFallback,
        false,
    ) {
        return Ok((value, stats));
    }
    run_image_work(move || {
        let stats = normalize_provider_images_with_profile(
            &mut value,
            ImageCompressionProfile::PayloadFallback,
        )?;
        Ok((value, stats))
    })
    .await
}

pub(crate) async fn normalize_anthropic_images_blocking(
    mut value: Value,
    profile: ImageCompressionProfile,
) -> Result<(Value, ImageNormalizationStats), GatewayError> {
    if let Some(stats) = try_normalize_anthropic_images_inline(&mut value, profile) {
        return Ok((value, stats));
    }
    run_image_work(move || {
        let mut stats = ImageNormalizationStats::default();
        normalize_anthropic_images(&mut value, profile, &mut stats)?;
        Ok((value, stats))
    })
    .await
}

pub(crate) async fn run_image_work<T, F>(work: F) -> Result<T, GatewayError>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, GatewayError> + Send + 'static,
{
    let permit = IMAGE_NORMALIZATION_PERMITS
        .acquire()
        .await
        .map_err(|error| GatewayError::Other(anyhow::Error::new(error)))?;

    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        work()
    })
    .await
    .map_err(|error| GatewayError::Other(anyhow::Error::new(error)))?
}

fn normalize_provider_images_with_profile(
    body: &mut Value,
    profile: ImageCompressionProfile,
) -> Result<ImageNormalizationStats, GatewayError> {
    let mut stats = ImageNormalizationStats::default();
    let Some(input) = body.get_mut("input").and_then(Value::as_array_mut) else {
        return Ok(stats);
    };
    let fresh_outputs = trailing_tool_output_run(input);
    for (index, item) in input.iter_mut().enumerate() {
        normalize_input_item_images(item, fresh_outputs.contains(&index), profile, &mut stats)?;
    }
    Ok(stats)
}

/// Indices covering the last run of tool outputs, provided the model has not
/// answered them. Developer/system guidance embedded in the run (such as a
/// Codex image resize notice) does not mean the earlier tool results were seen.
///
/// Those results are new in this request, so inlining their images costs nothing
/// the provider had already cached. Every earlier tool output is settled history
/// that has to stay byte-identical, so its images become a stable marker. When
/// the model answers, this run stops being the tail and its images are replaced
/// on the next turn, which rewrites only what was previously the last message.
fn trailing_tool_output_run(input: &[Value]) -> Range<usize> {
    let Some(end) = input.iter().rposition(is_tool_output) else {
        return 0..0;
    };
    if input[end + 1..].iter().any(is_model_output) {
        return 0..0;
    }
    let mut start = end;
    while start > 0 {
        let item = &input[start - 1];
        if !is_tool_output(item)
            && !matches!(input_message_role(item), Some("developer" | "system"))
        {
            break;
        }
        start -= 1;
    }
    start..end + 1
}

fn is_tool_output(item: &Value) -> bool {
    match item.get("type").and_then(Value::as_str) {
        Some("function_call_output" | "custom_tool_call_output") => true,
        Some("tool_search_output") => {
            item.get("execution").and_then(Value::as_str) == Some("client")
        }
        _ => false,
    }
}

/// Items the model produced. Everything a client contributes is either a
/// user-side message or a tool result, so treating the rest as model output errs
/// toward cache stability.
fn is_model_output(item: &Value) -> bool {
    !is_tool_output(item)
        && !matches!(
            input_message_role(item),
            Some("user" | "developer" | "system")
        )
}

fn input_message_role(item: &Value) -> Option<&str> {
    // The Responses converter also accepts role/content messages without a type.
    let item_type = item.get("type").and_then(Value::as_str);
    if item_type == Some("message") || (item_type.is_none() && item.get("content").is_some()) {
        item.get("role").and_then(Value::as_str)
    } else {
        None
    }
}

/// Sorts JSON object keys so provider-visible request bytes do not depend on the
/// insertion order of an incoming Responses payload.
///
/// `serde_json` already serializes objects in key order unless something in the
/// dependency graph enables its `preserve_order` feature, and Cargo features are
/// additive across the graph. Probing once keeps the guarantee without walking
/// every request body in the common build.
pub(super) fn canonicalize_provider_json(value: &mut Value) {
    if json_object_order_is_stable() {
        return;
    }
    sort_object_keys(value);
}

fn json_object_order_is_stable() -> bool {
    static STABLE: OnceLock<bool> = OnceLock::new();
    *STABLE.get_or_init(|| {
        let mut probe = serde_json::Map::new();
        probe.insert("b".to_owned(), Value::Bool(true));
        probe.insert("a".to_owned(), Value::Bool(false));
        serde_json::to_vec(&Value::Object(probe))
            .is_ok_and(|encoded| encoded.as_slice() == br#"{"a":false,"b":true}"#)
    })
}

fn sort_object_keys(value: &mut Value) {
    match value {
        Value::Array(items) => {
            for item in items {
                sort_object_keys(item);
            }
        }
        Value::Object(object) => {
            let mut entries = std::mem::take(object).into_iter().collect::<Vec<_>>();
            for (_, value) in &mut entries {
                sort_object_keys(value);
            }
            entries.sort_by(|left, right| left.0.cmp(&right.0));
            object.extend(entries);
        }
        _ => {}
    }
}

fn normalize_input_item_images(
    item: &mut Value,
    is_fresh_tool_output: bool,
    profile: ImageCompressionProfile,
    stats: &mut ImageNormalizationStats,
) -> Result<(), GatewayError> {
    match item.get("type").and_then(Value::as_str) {
        Some("message") => {
            if let Some(parts) = item.get_mut("content").and_then(Value::as_array_mut) {
                for part in parts {
                    normalize_image_part(part, profile, stats)?;
                }
            }
        }
        Some("function_call_output" | "custom_tool_call_output") => {
            if !is_fresh_tool_output {
                replace_tool_output_images(item, stats);
                return Ok(());
            }
            // A fresh observation still has to fit the payload budget. Failing the
            // whole turn over one screenshot is worse than sending the marker, so
            // degrade instead of erroring.
            if let Err(error) = normalize_tool_output_images(item, profile, stats) {
                tracing::warn!(
                    error = %error,
                    "tool image could not be normalized, sending the cache-stable marker instead"
                );
                replace_tool_output_images(item, stats);
            }
        }
        _ => {}
    }
    Ok(())
}

/// Compresses the images of a tool output, committing only if every image in it
/// normalizes, so a failure cannot leave a half-rewritten history item.
fn normalize_tool_output_images(
    item: &mut Value,
    profile: ImageCompressionProfile,
    stats: &mut ImageNormalizationStats,
) -> Result<(), GatewayError> {
    let Some(parts) = item.get("output").and_then(Value::as_array) else {
        return Ok(());
    };
    let mut fresh = ImageNormalizationStats::default();
    let mut replacements = Vec::new();
    for (index, part) in parts.iter().enumerate() {
        if !compressible_image_part(part) {
            continue;
        }
        let Some(image_url) = part.get("image_url").and_then(image_url_str) else {
            continue;
        };
        let Some((media_type, data)) = data_image_url_parts(image_url) else {
            continue;
        };
        let Some(normalized) = normalize_cached_data_image(
            media_type,
            data,
            profile,
            "input image is not valid base64; forwarding it unchanged",
        )?
        else {
            continue;
        };
        if normalized != image_url {
            fresh.normalized_images += 1;
            fresh.saved_bytes += image_url.len().saturating_sub(normalized.len());
            replacements.push((index, normalized));
        }
    }
    if fresh.normalized_images > 0 {
        let Some(parts) = item.get_mut("output").and_then(Value::as_array_mut) else {
            return Err(GatewayError::Other(anyhow::anyhow!(
                "image output changed during normalization"
            )));
        };
        for (index, normalized) in replacements {
            let image_url = &mut parts[index]["image_url"];
            match image_url {
                Value::String(url) => *url = normalized,
                Value::Object(object) => {
                    object.insert("url".to_owned(), Value::String(normalized));
                }
                _ => {}
            }
        }
        stats.normalized_images += fresh.normalized_images;
        stats.saved_bytes += fresh.saved_bytes;
    }
    Ok(())
}

fn replace_tool_output_images(item: &mut Value, stats: &mut ImageNormalizationStats) {
    let Some(parts) = item.get_mut("output").and_then(Value::as_array_mut) else {
        return;
    };
    let mut removed = 0;
    let mut removed_bytes = 0;
    parts.retain(|part| {
        let embedded_image = (part.get("type").and_then(Value::as_str) == Some("input_image"))
            && part
                .get("image_url")
                .and_then(image_url_str)
                .is_some_and(|url| url.starts_with("data:image/"));
        if embedded_image {
            removed += 1;
            removed_bytes += part
                .get("image_url")
                .and_then(image_url_str)
                .map_or(0, str::len);
            false
        } else {
            true
        }
    });
    if removed == 0 {
        return;
    }
    stats.omitted_tool_images += removed;
    stats.saved_bytes += removed_bytes;
    // Always leave a marker. Dropping the image silently would let the model
    // read the surrounding text as the complete tool result.
    parts.push(json!({"type":"input_text","text":TOOL_IMAGE_PLACEHOLDER}));
    // The rewritten parts no longer align with the original native content.
    if let Some(native_block) = item
        .get_mut("__mixin_native_block")
        .and_then(Value::as_object_mut)
    {
        native_block.remove("content");
    }
}

fn normalize_image_part(
    part: &mut Value,
    profile: ImageCompressionProfile,
    stats: &mut ImageNormalizationStats,
) -> Result<(), GatewayError> {
    if !compressible_image_part(part) {
        return Ok(());
    }
    let Some(image_url) = part.get_mut("image_url") else {
        return Ok(());
    };
    let Some(original_url) = image_url_str(image_url) else {
        return Ok(());
    };
    let Some((media_type, data)) = data_image_url_parts(original_url) else {
        return Ok(());
    };
    let Some(normalized) = normalize_cached_data_image(
        media_type,
        data,
        profile,
        "input image is not valid base64; forwarding it unchanged",
    )?
    else {
        return Ok(());
    };
    stats.normalized_images += 1;
    stats.saved_bytes += original_url.len().saturating_sub(normalized.len());
    match image_url {
        Value::String(url) => *url = normalized,
        Value::Object(object) => {
            object.insert("url".to_owned(), Value::String(normalized));
        }
        _ => {}
    }
    Ok(())
}

fn normalize_anthropic_images(
    value: &mut Value,
    profile: ImageCompressionProfile,
    stats: &mut ImageNormalizationStats,
) -> Result<(), GatewayError> {
    match value {
        Value::Array(items) => {
            for item in items {
                normalize_anthropic_images(item, profile, stats)?;
            }
        }
        Value::Object(object) => {
            if object.get("type").and_then(Value::as_str) == Some("image")
                && let Some(source) = object.get_mut("source").and_then(Value::as_object_mut)
                && source.get("type").and_then(Value::as_str) == Some("base64")
            {
                let media_type = source
                    .get("media_type")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let data = source
                    .get("data")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                if let (Some(media_type), Some(data)) = (media_type, data)
                    && let Some(normalized) = normalize_cached_data_image(
                        &media_type,
                        &data,
                        profile,
                        "Anthropic image is not valid base64; forwarding it unchanged",
                    )?
                    && let Some((normalized_media_type, normalized_data)) =
                        data_image_url_parts(&normalized)
                {
                    stats.normalized_images += 1;
                    stats.saved_bytes += data.len().saturating_sub(normalized_data.len());
                    source.insert(
                        "media_type".to_owned(),
                        Value::String(normalized_media_type.to_owned()),
                    );
                    source.insert("data".to_owned(), Value::String(normalized_data.to_owned()));
                }
                return Ok(());
            }
            for nested in object.values_mut() {
                normalize_anthropic_images(nested, profile, stats)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn image_url_str(value: &Value) -> Option<&str> {
    value
        .as_str()
        .or_else(|| value.get("url").and_then(Value::as_str))
}

fn data_image_url_parts(url: &str) -> Option<(&str, &str)> {
    let data_url = url.strip_prefix("data:")?;
    let (media_type, data) = data_url.split_once(";base64,")?;
    if media_type.starts_with("image/") {
        Some((media_type, data))
    } else {
        None
    }
}

fn normalize_image_bytes(
    media_type: &str,
    raw: &[u8],
    profile: ImageCompressionProfile,
) -> Result<Option<String>, GatewayError> {
    if raw.is_empty() {
        return Ok(None);
    }
    let Some((compressed, compressed_media_type)) = compress_for_vision(raw, media_type, profile)?
    else {
        return Ok(None);
    };
    if compressed.len() >= raw.len() {
        return Ok(None);
    }
    Ok(Some(format!(
        "data:{compressed_media_type};base64,{}",
        STANDARD.encode(compressed)
    )))
}

/// Guards against decompression bombs by refusing to decode images whose
/// declared dimensions blow past the pixel budget.
fn exceeds_decode_budget(width: u32, height: u32) -> bool {
    u64::from(width) * u64::from(height) > MAX_DECODE_PIXELS
}

fn compress_for_vision<'a>(
    raw: &'a [u8],
    media_type: &'a str,
    profile: ImageCompressionProfile,
) -> Result<Option<(Vec<u8>, &'a str)>, GatewayError> {
    if !matches!(
        media_type,
        "image/png" | "image/jpeg" | "image/gif" | "image/webp"
    ) {
        return Ok(None);
    }
    let Some((format, width, height)) = inspect_image(raw) else {
        return Ok(None);
    };
    if exceeds_decode_budget(width, height) {
        tracing::warn!(
            width,
            height,
            "input image exceeds the safe decode pixel budget; forwarding unchanged"
        );
        return Ok(None);
    }
    if should_forward_gif_unchanged(media_type, profile, width, height) {
        return Ok(None);
    }

    let decoded = match ImageReader::with_format(Cursor::new(raw), format).decode() {
        Ok(decoded) => decoded,
        Err(error) => {
            tracing::warn!(%error, "input image could not be decoded; forwarding unchanged");
            return Ok(None);
        }
    };
    let (resized, target_width, target_height) = resize_for_vision(decoded, width, height, profile);
    encode_for_vision(resized, media_type, profile, target_width, target_height)
}

fn inspect_image(raw: &[u8]) -> Option<(image::ImageFormat, u32, u32)> {
    let reader = match ImageReader::new(Cursor::new(raw)).with_guessed_format() {
        Ok(reader) => reader,
        Err(error) => {
            tracing::warn!(%error, "input image format could not be detected; forwarding unchanged");
            return None;
        }
    };
    let format = reader.format()?;
    match reader.into_dimensions() {
        Ok((width, height)) => Some((format, width, height)),
        Err(error) => {
            tracing::warn!(%error, "input image dimensions could not be read; forwarding unchanged");
            None
        }
    }
}

fn should_forward_gif_unchanged(
    media_type: &str,
    profile: ImageCompressionProfile,
    width: u32,
    height: u32,
) -> bool {
    profile == ImageCompressionProfile::Primary
        && media_type == "image/gif"
        && width <= MAX_VISION_DIM
        && height <= MAX_VISION_DIM
}

fn resize_for_vision(
    decoded: DynamicImage,
    width: u32,
    height: u32,
    profile: ImageCompressionProfile,
) -> (DynamicImage, u32, u32) {
    let max_side = match profile {
        ImageCompressionProfile::Primary => MAX_VISION_DIM,
        ImageCompressionProfile::PayloadFallback => FALLBACK_VISION_DIM,
    };
    let (target_width, target_height) = if width > max_side || height > max_side {
        scaled_dims(width, height, max_side)
    } else {
        (width, height)
    };
    let resized = if (target_width, target_height) == (width, height) {
        decoded
    } else {
        decoded.resize_exact(
            target_width,
            target_height,
            image::imageops::FilterType::CatmullRom,
        )
    };
    (resized, target_width, target_height)
}

fn encode_for_vision(
    resized: DynamicImage,
    media_type: &str,
    profile: ImageCompressionProfile,
    target_width: u32,
    target_height: u32,
) -> Result<Option<(Vec<u8>, &str)>, GatewayError> {
    let mut out = Vec::new();
    let preserve_alpha = profile == ImageCompressionProfile::Primary
        && media_type == "image/png"
        && image_has_transparency(&resized);
    let output_media_type = if preserve_alpha {
        "image/png"
    } else {
        "image/jpeg"
    };
    if preserve_alpha {
        let rgba = resized.to_rgba8();
        if let Err(error) = PngEncoder::new(&mut out).write_image(
            &rgba,
            target_width,
            target_height,
            ColorType::Rgba8.into(),
        ) {
            tracing::warn!(%error, "input image could not be encoded; forwarding unchanged");
            return Ok(None);
        }
    } else {
        let quality = match profile {
            ImageCompressionProfile::Primary => 85,
            ImageCompressionProfile::PayloadFallback => 65,
        };
        if let Err(error) = JpegEncoder::new_with_quality(&mut out, quality)
            .encode_image(&DynamicImage::ImageRgb8(flatten_onto_white(&resized)))
        {
            tracing::warn!(%error, "input image could not be encoded; forwarding unchanged");
            return Ok(None);
        }
    }
    Ok(Some((out, output_media_type)))
}

fn image_has_transparency(image: &DynamicImage) -> bool {
    match image {
        DynamicImage::ImageRgba8(rgba) => rgba.pixels().any(|pixel| pixel[3] != u8::MAX),
        DynamicImage::ImageLumaA8(luma_alpha) => {
            luma_alpha.pixels().any(|pixel| pixel[1] != u8::MAX)
        }
        _ => image.color().has_alpha() && image.pixels().any(|(_, _, pixel)| pixel[3] != u8::MAX),
    }
}

fn flatten_onto_white(image: &DynamicImage) -> RgbImage {
    match image {
        DynamicImage::ImageRgb8(rgb) => rgb.clone(),
        DynamicImage::ImageRgba8(rgba) => {
            let (width, height) = rgba.dimensions();
            let mut out = Vec::with_capacity((width as usize) * (height as usize) * 3);
            for pixel in rgba.as_raw().as_chunks::<4>().0 {
                let alpha = u16::from(pixel[3]);
                if alpha == 255 {
                    out.extend_from_slice(&pixel[..3]);
                } else {
                    let inv = 255 * (255 - alpha) + 127;
                    out.push(((u16::from(pixel[0]) * alpha + inv) / 255) as u8);
                    out.push(((u16::from(pixel[1]) * alpha + inv) / 255) as u8);
                    out.push(((u16::from(pixel[2]) * alpha + inv) / 255) as u8);
                }
            }
            RgbImage::from_raw(width, height, out)
                .unwrap_or_else(|| flatten_onto_white_generic(image))
        }
        _ => flatten_onto_white_generic(image),
    }
}

fn flatten_onto_white_generic(image: &DynamicImage) -> RgbImage {
    RgbImage::from_fn(image.width(), image.height(), |x, y| {
        let pixel = image.get_pixel(x, y);
        let alpha = u16::from(pixel[3]);
        let blend =
            |channel: u8| ((u16::from(channel) * alpha + 255 * (255 - alpha) + 127) / 255) as u8;
        Rgb([blend(pixel[0]), blend(pixel[1]), blend(pixel[2])])
    })
}

fn scaled_dims(width: u32, height: u32, max_side: u32) -> (u32, u32) {
    if width >= height {
        let scaled_height = (u64::from(height) * u64::from(max_side) / u64::from(width)).max(1);
        (max_side, scaled_height as u32)
    } else {
        let scaled_width = (u64::from(width) * u64::from(max_side) / u64::from(height)).max(1);
        (scaled_width as u32, max_side)
    }
}

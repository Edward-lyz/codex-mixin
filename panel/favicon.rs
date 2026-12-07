//! Authenticated website favicon proxy and disk cache for custom providers.
//!
//! Favicons are fetched only from validated public hosts with per-hop DNS
//! pinning, decoded and normalized to 64x64 PNGs, and stored under
//! `~/.codex-mixin/provider-icons/v3-{provider_hash}-{origin_hash}-{content_hash}.png`.

//! Raw remote SVGs are never served directly (the root crate intentionally
//! omits an SVG rasterizer); SVG-only sites fall back to the public PNG
//! rasterizer or share normalized PNGs cached by the desktop shell.

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use codex_mixin::config::{effective_stored_config, stored_config_path};
use image::imageops::FilterType;
use image::{GenericImageView, ImageFormat, RgbaImage};
use ring::digest::{SHA256, digest};
use tempfile::NamedTempFile;
use tokio::sync::{Mutex as AsyncMutex, Semaphore};
use url::Url;

const ICON_SIZE: u32 = 64;
const MIN_ICON_DIM: u32 = 8;
const MAX_DECODE_DIM: u32 = 2048;
const MAX_DECODE_ALLOC_BYTES: u64 = 16 * 1024 * 1024;
const MAX_CONCURRENT_DECODES: usize = 4;
const CACHE_TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const FAILURE_COOLDOWN: Duration = Duration::from_secs(5 * 60);
const DIRECT_TIMEOUT: Duration = Duration::from_secs(3);
const FALLBACK_TIMEOUT: Duration = Duration::from_secs(4);
const MAX_HTML_BYTES: usize = 256 * 1024;
const MAX_ICON_BYTES: usize = 512 * 1024;
const MAX_CANDIDATES: usize = 6;
const MAX_REDIRECTS: usize = 3;
const PNG_MAGIC: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
const USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

fn failure_cache() -> &'static Mutex<HashMap<String, Instant>> {
    static CACHE: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn inflight_locks() -> &'static Mutex<HashMap<String, Arc<AsyncMutex<()>>>> {
    static LOCKS: OnceLock<Mutex<HashMap<String, Arc<AsyncMutex<()>>>>> = OnceLock::new();
    LOCKS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn decode_semaphore() -> &'static Arc<Semaphore> {
    static SEM: OnceLock<Arc<Semaphore>> = OnceLock::new();
    SEM.get_or_init(|| Arc::new(Semaphore::new(MAX_CONCURRENT_DECODES)))
}

fn key_lock(key: &str) -> Arc<AsyncMutex<()>> {
    if let Ok(mut map) = inflight_locks().lock() {
        return map
            .entry(key.to_owned())
            .or_insert_with(|| Arc::new(AsyncMutex::new(())))
            .clone();
    }
    Arc::new(AsyncMutex::new(()))
}

pub(super) async fn load_provider_favicon(
    provider_id: &str,
    expected_website: Option<&str>,
) -> Option<Vec<u8>> {
    let website_url = lookup_custom_website_url(provider_id)?;
    let (origin, host) = parse_origin(&website_url)?;
    if !is_public_host(&host) {
        return None;
    }
    if let Some(expected) = expected_website
        && parse_origin(expected).is_none_or(|(expected_origin, _)| expected_origin != origin)
    {
        return None;
    }
    let key = cache_key(provider_id, &origin);

    if let Some(bytes) = read_fresh_cache(provider_id, &origin) {
        return Some(bytes);
    }

    let lock = key_lock(&key);
    let _guard = lock.lock().await;

    if let Some(bytes) = read_fresh_cache(provider_id, &origin) {
        return Some(bytes);
    }
    if in_failure_cooldown(&key) {
        return read_any_cache(provider_id, &origin);
    }

    let fetched = match fetch_direct(&origin).await {
        Some(png) => Some(png),
        None => fetch_public_fallback(&origin, &host).await,
    };
    let Some(png) = fetched else {
        if let Ok(mut map) = failure_cache().lock() {
            map.insert(key, Instant::now());
        }
        return read_any_cache(provider_id, &origin);
    };

    let still_current = lookup_custom_website_url(provider_id)
        .and_then(|url| parse_origin(&url))
        .is_some_and(|(current_origin, _)| current_origin == origin);
    if still_current {
        let _ = write_cache(provider_id, &origin, &png);
    }
    Some(png)
}

fn lookup_custom_website_url(provider_id: &str) -> Option<String> {
    let config = effective_stored_config().ok()?;
    let provider = config.providers.iter().find(|p| p.id == provider_id)?;
    if codex_mixin::provider::spec_for(provider.preset_id.as_deref()).icon != "custom" {
        return None;
    }
    provider
        .website_url
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn in_failure_cooldown(key: &str) -> bool {
    failure_cache()
        .lock()
        .ok()
        .and_then(|map| map.get(key).copied())
        .is_some_and(|at| Instant::now().duration_since(at) < FAILURE_COOLDOWN)
}

async fn fetch_direct(origin: &str) -> Option<Vec<u8>> {
    let mut candidates = Vec::new();
    if let Some((final_url, html)) = fetch_html(origin).await {
        for href in extract_icon_hrefs(&html) {
            if let Some(resolved) = resolve_url(&final_url, &href) {
                push_unique(&mut candidates, resolved);
            }
        }
    }
    for suffix in ["/favicon.png", "/favicon.ico"] {
        push_unique(&mut candidates, format!("{origin}{suffix}"));
    }
    for url in candidates.into_iter().take(MAX_CANDIDATES) {
        if let Some(bytes) = fetch_icon_bytes(&url, DIRECT_TIMEOUT).await
            && let Some(png) = decode_to_png_bounded(bytes).await
        {
            return Some(png);
        }
    }
    None
}

async fn fetch_public_fallback(origin: &str, host: &str) -> Option<Vec<u8>> {
    if !is_public_host(host) {
        return None;
    }
    let encoded = percent_encode(origin);
    let url = format!(
        "https://t2.gstatic.com/faviconV2?client=SOCIAL&type=FAVICON&fallback_opts=TYPE,SIZE,URL&url={encoded}&size={ICON_SIZE}"
    );
    let bytes = fetch_icon_bytes(&url, FALLBACK_TIMEOUT).await?;
    decode_to_png_bounded(bytes).await
}

async fn decode_to_png_bounded(bytes: Vec<u8>) -> Option<Vec<u8>> {
    let permit = Arc::clone(decode_semaphore()).acquire_owned().await.ok()?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        decode_to_png(&bytes)
    })
    .await
    .ok()
    .flatten()
}

async fn fetch_html(url: &str) -> Option<(String, String)> {
    let (final_url, response) = fetch_with_redirects(
        url,
        "text/html,application/xhtml+xml;q=0.9,*/*;q=0.8",
        DIRECT_TIMEOUT,
    )
    .await?;
    let bytes = read_limited(response, MAX_HTML_BYTES).await?;
    Some((final_url, String::from_utf8_lossy(&bytes).into_owned()))
}

async fn fetch_icon_bytes(url: &str, timeout: Duration) -> Option<Vec<u8>> {
    let (_, response) = fetch_with_redirects(url, "image/*,*/*;q=0.5", timeout).await?;
    if let Some(ct) = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
    {
        let lower = ct.to_ascii_lowercase();
        if lower.starts_with("text/html")
            || lower.starts_with("application/json")
            || lower.contains("image/svg")
        {
            return None;
        }
    }
    let bytes = read_limited(response, MAX_ICON_BYTES).await?;
    if bytes.is_empty() || looks_like_html(&bytes) {
        return None;
    }
    Some(bytes)
}

async fn fetch_with_redirects(
    start_url: &str,
    accept: &str,
    timeout: Duration,
) -> Option<(String, reqwest::Response)> {
    let mut current = start_url.to_owned();
    for _ in 0..=MAX_REDIRECTS {
        let parsed = parse_public_url(&current)?;
        let host = parsed.host_str()?.to_ascii_lowercase();
        let port = parsed.port_or_known_default()?;
        let addrs = resolve_public_addrs(&host, port).await?;
        let client = reqwest::Client::builder()
            .timeout(timeout)
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .resolve_to_addrs(&host, &addrs)
            .build()
            .ok()?;
        let response = client
            .get(parsed.as_str())
            .header(reqwest::header::USER_AGENT, USER_AGENT)
            .header(reqwest::header::ACCEPT, accept)
            .send()
            .await
            .ok()?;
        let status = response.status();
        if status.is_redirection() {
            let location = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|value| value.to_str().ok())?;
            let next = resolve_url(parsed.as_str(), location)?;
            if next == current {
                return None;
            }
            current = next;
            continue;
        }
        if !status.is_success() {
            return None;
        }
        return Some((parsed.to_string(), response));
    }
    None
}

async fn resolve_public_addrs(host: &str, port: u16) -> Option<Vec<SocketAddr>> {
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host, port)).await.ok()?.collect();
    let allow_fake_ip = if addrs.iter().any(|addr| is_fake_ip_addr(addr.ip())) {
        local_fake_ip_dns_active().await
    } else {
        false
    };
    if addrs.is_empty()
        || addrs
            .iter()
            .any(|addr| !is_allowed_ip(addr.ip(), allow_fake_ip))
    {
        return None;
    }
    Some(addrs)
}

fn is_fake_ip_addr(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, _, _] = v4.octets();
            a == 198 && (b & 0xfe) == 18
        }
        IpAddr::V6(v6) => v6.to_ipv4_mapped().is_some_and(|v4| {
            let [a, b, _, _] = v4.octets();
            a == 198 && (b & 0xfe) == 18
        }),
    }
}

const FAKE_IP_PROBE_TTL: Duration = Duration::from_secs(15);

/// Checks with a short TTL whether the host is currently running a local TUN
/// Fake-IP resolver (Clash/Mihomo/Surge) by requiring two distinct well-known
/// public hosts (`t2.gstatic.com` and `one.one.one.one`) to resolve exclusively
/// into 198.18.0.0/15. Re-checks after network changes so 198.18.0.0/15 is
/// never left open for the process lifetime once a TUN disconnects.
async fn local_fake_ip_dns_active() -> bool {
    static CACHE: OnceLock<Mutex<Option<(Instant, bool)>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(guard) = cache.lock()
        && let Some((checked_at, active)) = *guard
        && checked_at.elapsed() < FAKE_IP_PROBE_TTL
    {
        return active;
    }
    let probes = [("t2.gstatic.com", 443), ("one.one.one.one", 443)];
    let mut active = true;
    for host in probes {
        let resolved = tokio::net::lookup_host(host)
            .await
            .ok()
            .map(Iterator::collect::<Vec<_>>);
        if !resolved.is_some_and(|addrs| {
            !addrs.is_empty() && addrs.iter().all(|addr| is_fake_ip_addr(addr.ip()))
        }) {
            active = false;
            break;
        }
    }
    if let Ok(mut guard) = cache.lock() {
        *guard = Some((Instant::now(), active));
    }
    active
}

async fn read_limited(mut response: reqwest::Response, limit: usize) -> Option<Vec<u8>> {
    if response
        .content_length()
        .is_some_and(|len| len > limit as u64)
    {
        return None;
    }
    let mut buf = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if buf.len().saturating_add(chunk.len()) > limit {
            return None;
        }
        buf.extend_from_slice(&chunk);
    }
    Some(buf)
}

fn looks_like_html(bytes: &[u8]) -> bool {
    let head = String::from_utf8_lossy(&bytes[..bytes.len().min(256)]).to_ascii_lowercase();
    let trimmed = head.trim_start();
    trimmed.starts_with("<!doctype") || trimmed.starts_with("<html") || trimmed.starts_with("<head")
}

fn decode_to_png(bytes: &[u8]) -> Option<Vec<u8>> {
    if bytes.starts_with(&[0, 0, 1, 0])
        && let Some(frame) = extract_ico_png_frame(bytes)
    {
        return normalize_raster_to_png(frame);
    }
    normalize_raster_to_png(bytes)
}

fn extract_ico_png_frame(bytes: &[u8]) -> Option<&[u8]> {
    if bytes.len() < 6 {
        return None;
    }
    let count = u16::from_le_bytes([bytes[4], bytes[5]]) as usize;
    let mut best: Option<(u32, &[u8])> = None;
    for index in 0..count.min(32) {
        let entry = 6 + index * 16;
        if entry + 16 > bytes.len() {
            break;
        }
        let width = match bytes[entry] {
            0 => 256u32,
            v => u32::from(v),
        };
        let size = u32::from_le_bytes([
            bytes[entry + 8],
            bytes[entry + 9],
            bytes[entry + 10],
            bytes[entry + 11],
        ]) as usize;
        let offset = u32::from_le_bytes([
            bytes[entry + 12],
            bytes[entry + 13],
            bytes[entry + 14],
            bytes[entry + 15],
        ]) as usize;
        let end = offset.checked_add(size)?;
        if end > bytes.len() || size < PNG_MAGIC.len() {
            continue;
        }
        let slice = &bytes[offset..end];
        if slice.starts_with(PNG_MAGIC) && best.is_none_or(|(best_w, _)| width > best_w) {
            best = Some((width, slice));
        }
    }
    best.map(|(_, slice)| slice)
}

fn normalize_raster_to_png(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut limits = image::Limits::no_limits();
    limits.max_image_width = Some(MAX_DECODE_DIM);
    limits.max_image_height = Some(MAX_DECODE_DIM);
    limits.max_alloc = Some(MAX_DECODE_ALLOC_BYTES);
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    reader.limits(limits);
    let decoded = reader.decode().ok()?;
    let (w, h) = decoded.dimensions();
    if w < MIN_ICON_DIM || h < MIN_ICON_DIM {
        return None;
    }
    let resized = decoded
        .resize(ICON_SIZE, ICON_SIZE, FilterType::Triangle)
        .to_rgba8();
    let (rw, rh) = resized.dimensions();
    let mut canvas = RgbaImage::new(ICON_SIZE, ICON_SIZE);
    let ox = (ICON_SIZE.saturating_sub(rw)) / 2;
    let oy = (ICON_SIZE.saturating_sub(rh)) / 2;
    image::imageops::overlay(&mut canvas, &resized, i64::from(ox), i64::from(oy));
    let mut out = Vec::new();
    image::DynamicImage::ImageRgba8(canvas)
        .write_to(&mut std::io::Cursor::new(&mut out), ImageFormat::Png)
        .ok()?;
    Some(out)
}

fn extract_icon_hrefs(html: &str) -> Vec<String> {
    let lower = html.to_ascii_lowercase();
    let mut scored: Vec<(u8, String)> = Vec::new();
    let mut cursor = 0;
    while let Some(rel_start) = lower[cursor..].find("<link") {
        let tag_start = cursor + rel_start;
        let Some(rel_end) = lower[tag_start..].find('>') else {
            break;
        };
        let tag_end = tag_start + rel_end + 1;
        let tag = &html[tag_start..tag_end];
        let tag_lower = &lower[tag_start..tag_end];
        if let Some(rel) = html_attr(tag, tag_lower, "rel") {
            let rel_lower = rel.to_ascii_lowercase();
            if rel_lower.contains("icon")
                && !rel_lower.contains("mask-icon")
                && let Some(href) = html_attr(tag, tag_lower, "href")
                && !href.is_empty()
                && !href.starts_with("data:")
            {
                let href_lower = href.to_ascii_lowercase();
                if !href_lower.ends_with(".svg") && !href_lower.contains(".svg?") {
                    let rank =
                        if rel_lower.contains("apple-touch-icon") || href_lower.contains(".png") {
                            0
                        } else {
                            1
                        };
                    scored.push((rank, href));
                }
            }
        }
        cursor = tag_end;
    }
    scored.sort_by_key(|(rank, _)| *rank);
    scored.into_iter().map(|(_, href)| href).collect()
}

fn html_attr(tag: &str, tag_lower: &str, name: &str) -> Option<String> {
    let bytes = tag_lower.as_bytes();
    let needle = name.as_bytes();
    let mut pos = 0;
    while pos + needle.len() < bytes.len() {
        let rel = tag_lower[pos..].find(name)?;
        let start = pos + rel;
        let before_ok = start == 0 || !bytes[start - 1].is_ascii_alphanumeric();
        let after = start + needle.len();
        if before_ok {
            let mut i = after;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < bytes.len() && bytes[i] == b'=' {
                i += 1;
                while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                if i >= bytes.len() {
                    return None;
                }
                let quote = bytes[i];
                if quote == b'"' || quote == b'\'' {
                    let val_start = i + 1;
                    let val_end = tag[val_start..].find(char::from(quote))? + val_start;
                    return Some(tag[val_start..val_end].trim().to_owned());
                }
                let val_end = tag[i..]
                    .find(|c: char| c.is_ascii_whitespace() || c == '>')
                    .map(|off| i + off)
                    .unwrap_or(tag.len());
                let mut value = tag[i..val_end].trim();
                if bytes.get(val_end) == Some(&b'>') {
                    value = value.strip_suffix('/').unwrap_or(value);
                }
                return Some(value.to_owned());
            }
        }
        pos = after;
    }
    None
}

fn resolve_url(base: &str, href: &str) -> Option<String> {
    let base_url = Url::parse(base).ok()?;
    let joined = base_url.join(href.trim()).ok()?;
    if !matches!(joined.scheme(), "http" | "https") {
        return None;
    }
    if !joined.username().is_empty() || joined.password().is_some() {
        return None;
    }
    Some(joined.to_string())
}

fn parse_public_url(raw: &str) -> Option<Url> {
    let parsed = Url::parse(raw).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    let host = parsed.host_str()?.to_ascii_lowercase();
    is_public_host(&host).then_some(parsed)
}

fn read_fresh_cache(provider_id: &str, origin: &str) -> Option<Vec<u8>> {
    let path = find_cached_file(provider_id, origin)?;
    if !is_fresh(&path) {
        return None;
    }
    fs::read(&path)
        .ok()
        .filter(|bytes| bytes.starts_with(PNG_MAGIC))
}

fn read_any_cache(provider_id: &str, origin: &str) -> Option<Vec<u8>> {
    let path = find_cached_file(provider_id, origin)?;
    fs::read(&path)
        .ok()
        .filter(|bytes| bytes.starts_with(PNG_MAGIC))
}

fn find_cached_file(provider_id: &str, origin: &str) -> Option<PathBuf> {
    let dir = icons_dir()?;
    let prefix = cache_origin_prefix(provider_id, origin);
    let entries = fs::read_dir(&dir).ok()?;
    let mut best: Option<(SystemTime, PathBuf)> = None;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !name.starts_with(&prefix) || !name.ends_with(".png") {
            continue;
        }
        let modified = entry
            .metadata()
            .ok()
            .and_then(|meta| meta.modified().ok())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        if best
            .as_ref()
            .is_none_or(|(best_time, _)| modified > *best_time)
        {
            best = Some((modified, entry.path()));
        }
    }
    best.map(|(_, path)| path)
}

fn write_cache(provider_id: &str, origin: &str, png: &[u8]) -> Option<PathBuf> {
    let dir = icons_dir()?;
    fs::create_dir_all(&dir).ok()?;
    let target_name = cache_filename(provider_id, origin, png);
    let target = dir.join(&target_name);
    let mut tmp = NamedTempFile::new_in(&dir).ok()?;
    tmp.write_all(png).ok()?;
    tmp.flush().ok()?;
    tmp.persist(&target).ok()?;
    remove_stale_origin_files(&dir, provider_id, origin, &target_name);
    Some(target)
}

fn remove_stale_origin_files(dir: &Path, provider_id: &str, origin: &str, keep: &str) {
    let prefix = cache_origin_prefix(provider_id, origin);
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name.starts_with(&prefix) && name != keep {
            let _ = fs::remove_file(entry.path());
        }
    }
}

fn icons_dir() -> Option<PathBuf> {
    stored_config_path()
        .parent()
        .map(|parent| parent.join("provider-icons"))
}

fn cache_key(provider_id: &str, origin: &str) -> String {
    format!(
        "{}:{}",
        short_hash(provider_id.as_bytes(), 8),
        short_hash(origin.as_bytes(), 8)
    )
}

fn cache_origin_prefix(provider_id: &str, origin: &str) -> String {
    format!(
        "v3-{}-{}-",
        short_hash(provider_id.as_bytes(), 8),
        short_hash(origin.as_bytes(), 8)
    )
}

fn cache_filename(provider_id: &str, origin: &str, png: &[u8]) -> String {
    format!(
        "{}{}.png",
        cache_origin_prefix(provider_id, origin),
        short_hash(png, 4)
    )
}

fn short_hash(bytes: &[u8], byte_len: usize) -> String {
    let hashed = digest(&SHA256, bytes);
    let mut out = String::with_capacity(byte_len * 2);
    for byte in hashed.as_ref().iter().take(byte_len) {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn parse_origin(raw: &str) -> Option<(String, String)> {
    let parsed = Url::parse(raw.trim()).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    let host = parsed.host_str()?.to_ascii_lowercase();
    let origin = match parsed.port() {
        Some(port) => format!("{}://{host}:{port}", parsed.scheme()),
        None => format!("{}://{host}", parsed.scheme()),
    };
    Some((origin, host))
}

fn is_public_host(host: &str) -> bool {
    !host.is_empty()
        && host != "localhost"
        && host.contains('.')
        && !host.ends_with(".local")
        && !host.ends_with(".localhost")
        && !host.ends_with(".internal")
        && !host.ends_with(".lan")
        && host.parse::<IpAddr>().is_err()
}

fn is_allowed_ip(ip: IpAddr, allow_fake_ip: bool) -> bool {
    if allow_fake_ip && is_fake_ip_addr(ip) {
        return true;
    }
    is_public_ip(ip)
}

fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_ipv4(v4),
        IpAddr::V6(v6) => is_public_ipv6(v6),
    }
}

fn is_public_ipv4(v4: Ipv4Addr) -> bool {
    let [a, b, c, _] = v4.octets();
    !(v4.is_private()
        || v4.is_loopback()
        || v4.is_link_local()
        || v4.is_broadcast()
        || v4.is_multicast()
        || v4.is_unspecified()
        || a == 0
        || (a == 100 && (b & 0xc0) == 64)
        || (a == 192 && b == 0 && c == 0)
        || (a == 192 && b == 0 && c == 2)
        || (a == 198 && (b & 0xfe) == 18)
        || (a == 198 && b == 51 && c == 100)
        || (a == 203 && b == 0 && c == 113)
        || a >= 240)
}

fn is_public_ipv6(v6: Ipv6Addr) -> bool {
    if let Some(v4) = v6.to_ipv4_mapped() {
        return is_public_ipv4(v4);
    }
    let seg = v6.segments();
    !(v6.is_loopback()
        || v6.is_unspecified()
        || v6.is_multicast()
        || (seg[0] & 0xfe00) == 0xfc00
        || (seg[0] & 0xffc0) == 0xfe80
        || (seg[0] == 0x2001 && seg[1] == 0x0db8))
}

fn is_fresh(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    let Ok(modified) = meta.modified() else {
        return false;
    };
    SystemTime::now()
        .duration_since(modified)
        .is_ok_and(|age| age < CACHE_TTL)
}

fn push_unique(list: &mut Vec<String>, item: String) {
    if !list.iter().any(|existing| existing == &item) {
        list.push(item);
    }
}

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len() * 2);
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

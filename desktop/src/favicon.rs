//! Fetches and caches website favicons for custom providers.
//!
//! Icons are normalized to 64x64 PNGs under `~/.codex-mixin/provider-icons/`
//! using `v3-{provider_hash}-{origin_hash}-{content_hash}.png` so distinct
//! provider IDs never collide and updated icons bust GPUI's path cache.

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use image::imageops::FilterType;
use image::{GenericImageView, ImageFormat, RgbaImage};
use sha2::{Digest, Sha256};
use ureq::ResponseExt;
use ureq::http::Uri;
use ureq::unversioned::resolver::{DefaultResolver, ResolvedSocketAddrs, Resolver};
use ureq::unversioned::transport::{DefaultConnector, NextTimeout};

use crate::model::Provider;

const ICON_SIZE: u32 = 64;
const MIN_ICON_DIM: u32 = 8;
const MAX_DECODE_DIM: u32 = 2048;
const MAX_DECODE_ALLOC_BYTES: u64 = 16 * 1024 * 1024;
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
static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug)]
struct PublicOnlyResolver;

impl Resolver for PublicOnlyResolver {
    fn resolve(
        &self,
        uri: &Uri,
        config: &ureq::config::Config,
        timeout: NextTimeout,
    ) -> Result<ResolvedSocketAddrs, ureq::Error> {
        let scheme = uri.scheme_str().unwrap_or_default();
        if scheme != "http" && scheme != "https" {
            return Err(ureq::Error::HostNotFound);
        }
        let host = uri.host().unwrap_or_default().to_ascii_lowercase();
        if !is_public_host(&host) {
            return Err(ureq::Error::HostNotFound);
        }
        let addrs = DefaultResolver::default().resolve(uri, config, timeout)?;
        let allow_fake_ip = if addrs.iter().any(|addr| is_fake_ip_addr(addr.ip())) {
            local_fake_ip_dns_active()
        } else {
            false
        };
        if addrs.is_empty()
            || addrs
                .iter()
                .any(|addr| !is_allowed_ip(addr.ip(), allow_fake_ip))
        {
            return Err(ureq::Error::HostNotFound);
        }
        Ok(addrs)
    }
}

#[derive(Clone)]
enum CacheEntry {
    Ready(PathBuf),
    Pending(Option<PathBuf>),
    Failed(Instant),
}

fn state() -> &'static Mutex<HashMap<String, CacheEntry>> {
    static STATE: OnceLock<Mutex<HashMap<String, CacheEntry>>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Returns the cached PNG path if this custom provider has a valid favicon on disk.
pub fn cached_path(provider_id: &str, icon: &str, website_url: Option<&str>) -> Option<PathBuf> {
    if icon != "custom" {
        return None;
    }
    let (origin, host) = parse_origin(website_url?)?;
    if !is_public_host(&host) {
        return None;
    }
    let key = cache_key(provider_id, &origin);
    if let Ok(map) = state().lock()
        && let Some(entry) = map.get(&key)
    {
        return match entry {
            CacheEntry::Ready(path) | CacheEntry::Pending(Some(path)) => Some(path.clone()),
            CacheEntry::Pending(None) | CacheEntry::Failed(_) => None,
        };
    }
    let path = find_cached_file(provider_id, &origin)?;
    if let Ok(mut map) = state().lock() {
        map.insert(key, CacheEntry::Ready(path.clone()));
    }
    Some(path)
}

/// Collects custom providers whose favicon is missing or older than `CACHE_TTL`,
/// marking them pending so concurrent refreshes do not duplicate work.
pub fn collect_missing(providers: &[Provider]) -> Vec<(String, String)> {
    let mut targets = Vec::new();
    let Ok(mut map) = state().lock() else {
        return targets;
    };
    let now = Instant::now();
    for provider in providers {
        if provider.icon != "custom" {
            continue;
        }
        let Some(url) = provider.website_url.as_deref() else {
            continue;
        };
        let Some((origin, host)) = parse_origin(url) else {
            continue;
        };
        if !is_public_host(&host) {
            continue;
        }
        let key = cache_key(&provider.id, &origin);
        match map.get(&key) {
            Some(CacheEntry::Pending(_)) => continue,
            Some(CacheEntry::Failed(at)) if now.duration_since(*at) < FAILURE_COOLDOWN => continue,
            Some(CacheEntry::Ready(path)) if is_fresh(path) => continue,
            _ => {}
        }
        let existing = find_cached_file(&provider.id, &origin);
        if existing.as_ref().is_some_and(|path| is_fresh(path)) {
            if let Some(path) = existing {
                map.insert(key, CacheEntry::Ready(path));
            }
            continue;
        }
        map.insert(key, CacheEntry::Pending(existing));
        targets.push((provider.id.clone(), origin));
    }
    targets
}

/// Fetches a batch of missing favicons on a worker thread. Returns true when at
/// least one PNG file was written so the UI can re-render.
pub fn fetch_batch(targets: Vec<(String, String)>) -> bool {
    let mut updated = false;
    for (provider_id, origin) in targets {
        if fetch_one(&provider_id, &origin) {
            updated = true;
        }
    }
    updated
}

fn fetch_one(provider_id: &str, origin: &str) -> bool {
    let Some((_, host)) = parse_origin(origin) else {
        return false;
    };
    if !is_public_host(&host) {
        return false;
    }
    let key = cache_key(provider_id, origin);
    let png = fetch_direct(origin).or_else(|| fetch_public_fallback(origin, &host));
    let Some(bytes) = png else {
        record_failure(&key);
        return false;
    };
    let Some(path) = write_cache(provider_id, origin, &bytes) else {
        record_failure(&key);
        return false;
    };
    if let Ok(mut map) = state().lock() {
        map.insert(key, CacheEntry::Ready(path));
    }
    true
}

fn record_failure(key: &str) {
    if let Ok(mut map) = state().lock() {
        match map.get(key).cloned() {
            Some(CacheEntry::Pending(Some(path))) => {
                map.insert(key.to_owned(), CacheEntry::Ready(path));
            }
            _ => {
                map.insert(key.to_owned(), CacheEntry::Failed(Instant::now()));
            }
        }
    }
}

fn fetch_direct(origin: &str) -> Option<Vec<u8>> {
    let agent = http_agent(DIRECT_TIMEOUT);
    let mut candidates = Vec::new();
    if let Some((final_url, html)) = fetch_html(&agent, origin) {
        for href in extract_icon_hrefs(&html) {
            if let Some(resolved) = resolve_url(&final_url, &href) {
                push_unique(&mut candidates, resolved);
            }
        }
    }
    for suffix in ["/favicon.svg", "/favicon.png", "/favicon.ico"] {
        push_unique(&mut candidates, format!("{origin}{suffix}"));
    }
    for url in candidates.into_iter().take(MAX_CANDIDATES) {
        if let Some(bytes) = fetch_icon_bytes(&agent, &url)
            && let Some(png) = decode_to_png(&bytes)
        {
            return Some(png);
        }
    }
    None
}

fn fetch_public_fallback(origin: &str, host: &str) -> Option<Vec<u8>> {
    if !is_public_host(host) {
        return None;
    }
    let agent = http_agent(FALLBACK_TIMEOUT);
    let encoded = percent_encode(origin);
    let url = format!(
        "https://t2.gstatic.com/faviconV2?client=SOCIAL&type=FAVICON&fallback_opts=TYPE,SIZE,URL&url={encoded}&size={ICON_SIZE}"
    );
    let bytes = fetch_icon_bytes(&agent, &url)?;
    decode_to_png(&bytes)
}

fn http_agent(timeout: Duration) -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        .timeout_global(Some(timeout))
        .max_redirects(0)
        .proxy(None)
        .http_status_as_error(false)
        .build();
    ureq::Agent::with_parts(config, DefaultConnector::default(), PublicOnlyResolver)
}

fn fetch_html(agent: &ureq::Agent, url: &str) -> Option<(String, String)> {
    let (final_url, response) = fetch_with_redirects(
        agent,
        url,
        "text/html,application/xhtml+xml;q=0.9,*/*;q=0.8",
    )?;
    let bytes = read_limited(response.into_body().into_reader(), MAX_HTML_BYTES)?;
    let html = String::from_utf8_lossy(&bytes).into_owned();
    Some((final_url, html))
}

fn fetch_icon_bytes(agent: &ureq::Agent, url: &str) -> Option<Vec<u8>> {
    let (_, response) = fetch_with_redirects(agent, url, "image/*,*/*;q=0.5")?;
    if let Some(ct) = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
    {
        let lower = ct.to_ascii_lowercase();
        if lower.starts_with("text/html") || lower.starts_with("application/json") {
            return None;
        }
    }
    let bytes = read_limited(response.into_body().into_reader(), MAX_ICON_BYTES)?;
    if bytes.is_empty() || looks_like_html(&bytes) {
        return None;
    }
    Some(bytes)
}

fn fetch_with_redirects(
    agent: &ureq::Agent,
    start_url: &str,
    accept: &str,
) -> Option<(String, ureq::http::Response<ureq::Body>)> {
    let mut current = start_url.to_owned();
    for _ in 0..=MAX_REDIRECTS {
        let (_, host) = parse_origin(&current)?;
        if !is_public_host(&host) {
            return None;
        }
        let response = agent
            .get(&current)
            .header("User-Agent", USER_AGENT)
            .header("Accept", accept)
            .call()
            .ok()?;
        let status = response.status().as_u16();
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            let location = response
                .headers()
                .get("location")
                .and_then(|value| value.to_str().ok())?;
            let next = resolve_url(&current, location)?;
            if next == current {
                return None;
            }
            current = next;
            continue;
        }
        if !response.status().is_success() {
            return None;
        }
        let final_url = response.get_uri().to_string();
        return Some((final_url, response));
    }
    None
}

fn read_limited(reader: impl Read, limit: usize) -> Option<Vec<u8>> {
    let mut buf = Vec::new();
    reader.take((limit + 1) as u64).read_to_end(&mut buf).ok()?;
    if buf.len() > limit {
        return None;
    }
    Some(buf)
}

fn looks_like_html(bytes: &[u8]) -> bool {
    let head = String::from_utf8_lossy(&bytes[..bytes.len().min(64)])
        .trim_start()
        .to_ascii_lowercase();
    head.starts_with("<!doctype") || head.starts_with("<html") || head.starts_with("<head")
}

fn extract_icon_hrefs(html: &str) -> Vec<String> {
    let lower = html.to_ascii_lowercase();
    let mut found = Vec::new();
    let mut cursor = 0;
    while let Some(rel_start) = lower[cursor..].find("<link") {
        let tag_start = cursor + rel_start;
        let Some(rel_end) = lower[tag_start..].find('>') else {
            break;
        };
        let tag = &html[tag_start..tag_start + rel_end + 1];
        cursor = tag_start + rel_end + 1;
        let Some(rel) = html_attr(tag, "rel") else {
            continue;
        };
        let rel_lower = rel.to_ascii_lowercase();
        let is_icon = rel_lower.split_whitespace().any(|tok| {
            matches!(
                tok,
                "icon" | "apple-touch-icon" | "apple-touch-icon-precomposed" | "mask-icon"
            )
        });
        if !is_icon {
            continue;
        }
        if let Some(href) = html_attr(tag, "href") {
            let trimmed = href.trim();
            if !trimmed.is_empty() && !trimmed.starts_with("data:") {
                found.push(trimmed.to_owned());
            }
        }
    }
    found
}

fn html_attr(tag: &str, name: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut pos = 0;
    while let Some(idx) = lower[pos..].find(name) {
        let start = pos + idx;
        let prev_ok = start == 0 || bytes[start - 1].is_ascii_whitespace();
        let after = start + name.len();
        pos = after;
        if !prev_ok || after >= bytes.len() {
            continue;
        }
        let rest = tag[after..].trim_start();
        let Some(rest) = rest.strip_prefix('=') else {
            continue;
        };
        let rest = rest.trim_start();
        if let Some(stripped) = rest.strip_prefix('"') {
            return stripped.split('"').next().map(str::to_owned);
        }
        if let Some(stripped) = rest.strip_prefix('\'') {
            return stripped.split('\'').next().map(str::to_owned);
        }
        let end = rest
            .find(|c: char| c.is_ascii_whitespace() || c == '>')
            .unwrap_or(rest.len());
        let mut value = &rest[..end];
        if rest.as_bytes().get(end) == Some(&b'>') {
            value = value.strip_suffix('/').unwrap_or(value);
        }
        return Some(value.to_owned());
    }
    None
}

fn resolve_url(base: &str, href: &str) -> Option<String> {
    if href.starts_with("http://") || href.starts_with("https://") {
        return Some(href.to_owned());
    }
    let (origin, _) = parse_origin(base)?;
    if href.starts_with("//") {
        let scheme = origin.split("://").next()?;
        return Some(format!("{scheme}:{href}"));
    }
    if href.starts_with('/') {
        return Some(format!("{origin}{href}"));
    }
    let base_no_query = base.split(['?', '#']).next().unwrap_or(base);
    let dir = match base_no_query.rfind('/') {
        Some(idx) if idx > origin.len() => &base_no_query[..=idx],
        _ => return Some(format!("{origin}/{href}")),
    };
    Some(format!("{dir}{href}"))
}

fn decode_to_png(bytes: &[u8]) -> Option<Vec<u8>> {
    if looks_like_svg(bytes) {
        return render_svg_to_png(bytes);
    }
    if bytes.starts_with(&[0, 0, 1, 0])
        && let Some(frame) = extract_ico_png_frame(bytes)
    {
        return normalize_raster_to_png(frame);
    }
    normalize_raster_to_png(bytes)
}

fn looks_like_svg(bytes: &[u8]) -> bool {
    let head = String::from_utf8_lossy(&bytes[..bytes.len().min(512)]).to_ascii_lowercase();
    head.contains("<svg")
}

fn render_svg_to_png(bytes: &[u8]) -> Option<Vec<u8>> {
    let text = std::str::from_utf8(bytes).ok()?;
    let mut options = resvg::usvg::Options::default();
    options.image_href_resolver.resolve_string = Box::new(|_, _| None);
    options.image_href_resolver.resolve_data = Box::new(|_, _, _| None);
    let tree = resvg::usvg::Tree::from_str(text, &options).ok()?;
    let size = tree.size();
    if size.width() <= 0.0 || size.height() <= 0.0 {
        return None;
    }
    let mut pixmap = resvg::tiny_skia::Pixmap::new(ICON_SIZE, ICON_SIZE)?;
    let scale = (ICON_SIZE as f32 / size.width()).min(ICON_SIZE as f32 / size.height());
    let dx = (ICON_SIZE as f32 - size.width() * scale) / 2.0;
    let dy = (ICON_SIZE as f32 - size.height() * scale) / 2.0;
    let transform = resvg::tiny_skia::Transform::from_scale(scale, scale).post_translate(dx, dy);
    resvg::render(&tree, transform, &mut pixmap.as_mut());
    pixmap.encode_png().ok()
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
        let Some(end) = offset.checked_add(size) else {
            continue;
        };
        if end > bytes.len() {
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

fn write_cache(provider_id: &str, origin: &str, png: &[u8]) -> Option<PathBuf> {
    let dir = icons_dir()?;
    fs::create_dir_all(&dir).ok()?;
    let target_name = cache_filename(provider_id, origin, png);
    let target = dir.join(&target_name);
    let (tmp, mut file) = create_temp_file(&dir, &target_name)?;
    if file.write_all(png).is_err() {
        drop(file);
        let _ = fs::remove_file(&tmp);
        return None;
    }
    drop(file);
    if fs::rename(&tmp, &target).is_err() {
        let _ = fs::remove_file(&tmp);
        return None;
    }
    remove_stale_origin_files(&dir, provider_id, origin, &target_name);
    Some(target)
}

fn create_temp_file(dir: &Path, target_name: &str) -> Option<(PathBuf, fs::File)> {
    let pid = std::process::id();
    for _ in 0..16 {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = dir.join(format!(".{target_name}.tmp-{pid}-{seq}"));
        match OpenOptions::new().write(true).create_new(true).open(&tmp) {
            Ok(file) => return Some((tmp, file)),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => return None,
        }
    }
    None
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
        let path = entry.path();
        if !is_valid_png_file(&path) {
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
            best = Some((modified, path));
        }
    }
    best.map(|(_, path)| path)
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
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(|home| {
            PathBuf::from(home)
                .join(".codex-mixin")
                .join("provider-icons")
        })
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
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(byte_len * 2);
    for byte in digest.iter().take(byte_len) {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn parse_origin(raw: &str) -> Option<(String, String)> {
    let trimmed = raw.trim();
    let (scheme, rest) = trimmed
        .strip_prefix("https://")
        .map(|rest| ("https", rest))
        .or_else(|| trimmed.strip_prefix("http://").map(|rest| ("http", rest)))?;
    let authority = rest.split(['/', '?', '#']).next()?.trim();
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let host = if authority.starts_with('[') {
        authority.split(']').next()?.trim_start_matches('[')
    } else {
        authority.split(':').next()?
    };
    if host.is_empty() {
        return None;
    }
    let host_lower = host.to_ascii_lowercase();
    let origin = format!("{scheme}://{}", authority.to_ascii_lowercase());
    Some((origin, host_lower))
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

fn local_fake_ip_dns_active() -> bool {
    use std::net::ToSocketAddrs;
    static CACHE: OnceLock<Mutex<Option<(Instant, bool)>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(guard) = cache.lock()
        && let Some((checked_at, active)) = *guard
        && checked_at.elapsed() < FAKE_IP_PROBE_TTL
    {
        return active;
    }
    let active = [("t2.gstatic.com", 443), ("one.one.one.one", 443)]
        .into_iter()
        .all(|host| {
            host.to_socket_addrs().ok().is_some_and(|addrs| {
                let list: Vec<_> = addrs.collect();
                !list.is_empty() && list.iter().all(|addr| is_fake_ip_addr(addr.ip()))
            })
        });
    if let Ok(mut guard) = cache.lock() {
        *guard = Some((Instant::now(), active));
    }
    active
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

fn is_valid_png_file(path: &Path) -> bool {
    let Ok(mut file) = fs::File::open(path) else {
        return false;
    };
    let mut header = [0u8; 8];
    file.read_exact(&mut header).is_ok() && &header == PNG_MAGIC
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

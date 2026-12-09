//! Favicon rules shared by the desktop and web shells. Both write the same v3
//! PNG cache. Transport, SVG support, and the choice of cache directory stay
//! with each shell; the parent supplies a truncated SHA-256 using its existing
//! crypto library.

use std::fs;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::Path;
use std::time::{Duration, SystemTime};

use image::imageops::FilterType;
use image::{GenericImageView, ImageFormat, RgbaImage};

use super::short_hash;

pub(super) const ICON_SIZE: u32 = 64;
const MIN_ICON_DIM: u32 = 8;
const MAX_DECODE_DIM: u32 = 2048;
const MAX_DECODE_ALLOC_BYTES: u64 = 16 * 1024 * 1024;
pub(super) const PNG_MAGIC: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
const CACHE_TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);

pub(super) fn normalize_raster_to_png(bytes: &[u8]) -> Option<Vec<u8>> {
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

pub(super) fn cache_key(provider_id: &str, origin: &str) -> String {
    format!(
        "{}:{}",
        short_hash(provider_id.as_bytes(), 8),
        short_hash(origin.as_bytes(), 8)
    )
}

pub(super) fn cache_origin_prefix(provider_id: &str, origin: &str) -> String {
    format!(
        "v3-{}-{}-",
        short_hash(provider_id.as_bytes(), 8),
        short_hash(origin.as_bytes(), 8)
    )
}

pub(super) fn cache_filename(provider_id: &str, origin: &str, png: &[u8]) -> String {
    format!(
        "{}{}.png",
        cache_origin_prefix(provider_id, origin),
        short_hash(png, 4)
    )
}

pub(super) fn remove_stale_origin_files(dir: &Path, provider_id: &str, origin: &str, keep: &str) {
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

pub(super) fn is_fresh(path: &Path) -> bool {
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

pub(super) fn is_public_host(host: &str) -> bool {
    !host.is_empty()
        && host != "localhost"
        && host.contains('.')
        && !host.ends_with(".local")
        && !host.ends_with(".localhost")
        && !host.ends_with(".internal")
        && !host.ends_with(".lan")
        && host.parse::<IpAddr>().is_err()
}

pub(super) fn is_fake_ip_addr(ip: IpAddr) -> bool {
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

pub(super) fn is_allowed_ip(ip: IpAddr, allow_fake_ip: bool) -> bool {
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

pub(super) fn push_unique(list: &mut Vec<String>, item: String) {
    if !list.iter().any(|existing| existing == &item) {
        list.push(item);
    }
}

pub(super) fn percent_encode(input: &str) -> String {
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

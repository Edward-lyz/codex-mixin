//! Recognizes Remote Mixin pairing links on the system clipboard. Only the
//! outer shape is matched here; the CLI validates and redeems the link.

use gpui_kit::{App, ClipboardItem, Global};
use sha2::{Digest as _, Sha256};

const SCHEMES: [&str; 3] = ["mixin+e2e://", "mixin+http://", "mixin://"];
// Match the CLI's link limit, so a large clipboard is never scanned.
const MAX_TEXT_BYTES: usize = 4096;
// The CLI encodes an 18-byte ticket as unpadded base64url.
const TICKET_LENGTH: usize = 24;

/// Digest of the last link this app copied, offered or submitted. The link is
/// a bearer credential, so it is not retained after the form closes.
struct Handled([u8; 32]);
impl Global for Handled {}

fn digest(link: &str) -> [u8; 32] {
    Sha256::digest(link.as_bytes()).into()
}

/// Keeps a link from being offered again.
pub fn mark_handled(link: &str, cx: &mut App) {
    cx.set_global(Handled(digest(link)));
}

/// Copies a link issued here without offering it back to its own sharer.
pub fn copy(link: String, cx: &mut App) {
    mark_handled(&link, cx);
    cx.write_to_clipboard(ClipboardItem::new_string(link));
}

/// Returns a pairing link from the clipboard, at most once per link.
pub fn take_from_clipboard(cx: &mut App) -> Option<String> {
    let text = cx.read_from_clipboard()?.text()?;
    let link = find_link(&text)?;
    if cx
        .try_global::<Handled>()
        .is_some_and(|handled| handled.0 == digest(link))
    {
        return None;
    }
    mark_handled(link, cx);
    Some(link.to_owned())
}

/// Finds a link even when it was copied together with a chat message.
fn find_link(text: &str) -> Option<&str> {
    if text.len() > MAX_TEXT_BYTES {
        return None;
    }
    // A message may mention the scheme or quote a broken link before the real one.
    SCHEMES
        .iter()
        .flat_map(|scheme| text.match_indices(scheme))
        .find_map(|(start, scheme)| {
            let link = &text[start..];
            let (address, tail) = link.split_once('#')?;
            let ticket = tail
                .bytes()
                .take_while(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
                .count();
            (address.len() > scheme.len()
                && address.bytes().all(|byte| byte.is_ascii_graphic())
                && ticket == TICKET_LENGTH)
                .then(|| &link[..address.len() + 1 + TICKET_LENGTH])
        })
}

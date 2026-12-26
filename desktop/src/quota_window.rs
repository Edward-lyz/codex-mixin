//! Compatibility with CLI quota entries that have no explicit duration.

pub(super) fn infer_seconds(
    window_seconds: Option<u64>,
    quota_id: Option<&str>,
    label: &str,
) -> Option<u64> {
    if let Some(seconds) = window_seconds.filter(|seconds| *seconds > 0) {
        return Some(seconds);
    }
    let id = quota_id.unwrap_or_default().trim().to_ascii_lowercase();
    let label = label.to_ascii_lowercase();
    // Older labels can have a provider prefix separated by a middle dot.
    // Descriptive text ending in "Weekly" alone does not establish a period.
    let label = label.rsplit('\u{b7}').next().unwrap_or_default().trim();
    // Match complete ID components, including the old compound IDs. A
    // numeric suffix or part of a name like "biweekly" is ambiguous.
    let has_id = |name: &str| {
        // Without a bucket ID the CLI joins the group and its caption with
        // a slash. Only a complete period name in that caption is evidence.
        if let Some((_, caption)) = id.split_once('/') {
            return caption.trim() == name;
        }
        !id.contains(char::is_whitespace)
            && id.match_indices(name).any(|(start, found)| {
                !id[..start].ends_with(char::is_alphanumeric)
                    && !id[start + found.len()..].starts_with(char::is_alphanumeric)
            })
    };
    if has_id("five_hour") || has_id("5h") || label == "5h" || label.ends_with(" 5h") {
        Some(5 * 3_600)
    } else if has_id("seven_day")
        || has_id("weekly")
        || has_id("7d")
        || matches!(label, "week" | "weekly" | "7d")
        || label.ends_with(" 7d")
    {
        Some(7 * 86_400)
    } else {
        // A billing month has no fixed duration. Its reset can still be
        // displayed, but a pace indicator needs a measured window length.
        None
    }
}

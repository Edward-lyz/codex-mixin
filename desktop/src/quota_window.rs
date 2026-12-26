//! Compatibility with CLI quota entries that have no explicit duration.

pub(super) fn infer_seconds(
    window_seconds: Option<u64>,
    quota_id: Option<&str>,
    label: &str,
) -> Option<u64> {
    if let Some(seconds) = window_seconds.filter(|seconds| *seconds > 0) {
        return Some(seconds);
    }
    let id = quota_id.unwrap_or_default().to_ascii_lowercase();
    let label = label.to_ascii_lowercase();
    // IDs include names such as "gemini-5h" and "Other Models/15h".
    // A suffix of a larger number must not select a shorter pace window.
    let has_id = |name: &str| {
        id.split(|ch: char| !ch.is_alphanumeric())
            .any(|part| part == name)
    };
    if id.contains("five_hour") || has_id("5h") || label == "5h" || label.ends_with(" 5h") {
        Some(5 * 3_600)
    } else if id.contains("seven_day")
        || id.contains("weekly")
        || has_id("7d")
        || label.contains("week")
        || label == "7d"
        || label.ends_with(" 7d")
    {
        Some(7 * 86_400)
    } else if id.contains("monthly") || label.contains("month") {
        Some(30 * 86_400)
    } else {
        None
    }
}

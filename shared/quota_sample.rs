//! A quota row is displayable even when its period cannot safely back a grant.
//! Built into both the CLI and its independent desktop shell.
use anyhow::{Context, ensure};

pub(crate) const UNSTARTED: i64 = i64::MAX;

pub(crate) fn measurement(
    used: Option<f64>,
    limit: Option<f64>,
    reset_at: Option<&str>,
    window_seconds: Option<u64>,
    kind: Option<&str>,
    now: i64,
) -> anyhow::Result<(f64, f64, i64)> {
    let limit = limit
        .filter(|n| n.is_finite() && *n > 0.)
        .context("invalid quota limit")?;
    let used = used
        .filter(|n| n.is_finite() && (0.0..=limit).contains(n))
        .context("invalid quota measurement")?;
    let reset = if let Some(at) = reset_at {
        chrono::DateTime::parse_from_rfc3339(at)?.timestamp()
    } else {
        // Credits is a unit, not a promise that the allowance never renews.
        let undated = match window_seconds {
            Some(span) => span > 0 && used == 0.,
            None => kind == Some("balance"),
        };
        ensure!(undated, "quota reset is not available");
        UNSTARTED
    };
    ensure!(reset > now, "quota window has expired");
    Ok((used, limit, reset))
}

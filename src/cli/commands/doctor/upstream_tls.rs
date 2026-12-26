use codex_mixin::provider::ProviderDefinition;

use crate::cli::commands::doctor::log::latest_upstream_certificate_failure;
use crate::cli::commands::doctor::{DoctorCheck, DoctorStatus};
use crate::cli::proxy_trust;

/// Separates three facts that are easy to conflate:
///
/// 1. the proxy policy gateway clients apply to the configured upstreams;
/// 2. whether the latest recorded gateway run rejected an upstream
///    certificate, read from the same log as `service logs`;
/// 3. whether interception is proven. It is not: an untrusted certificate
///    also comes from an expired, self-signed or enterprise-reissued upstream
///    certificate with no proxy involved, so nothing here claims a proxy
///    re-signed anything.
///
/// The event belongs to the latest run in the log, which may belong to a
/// gateway process that has already exited.
pub(super) fn check_upstream_tls_trust(providers: &[ProviderDefinition]) -> DoctorCheck {
    const ID: &str = "upstream_tls_trust";
    const NAME: &str = "Upstream TLS trust";
    let report = proxy_trust::report(providers);
    let certificate_failure = latest_upstream_certificate_failure();
    match (certificate_failure, report.in_effect) {
        (Some(summary), true) => DoctorCheck::new(
            ID,
            NAME,
            DoctorStatus::Error,
            format!("{summary} in the latest gateway run, and a proxy is configured"),
        )
        .detail(format!("event: {summary}"))
        .hint(format!(
            "confirm whether the proxy intercepts TLS for these hosts: {}",
            proxy_targets(&report)
        )),
        (Some(summary), false) => DoctorCheck::new(
            ID,
            NAME,
            DoctorStatus::Error,
            format!("{summary} in the latest gateway run with no proxy configured"),
        )
        .detail(format!("event: {summary}"))
        .hint(
            "no proxy is configured for these upstreams. Check the upstream certificate itself: \
             validity dates, the chain it presents, and whether an enterprise or self-signed CA \
             must be trusted. `codex-mixin service logs -n 200` has the underlying error.",
        ),
        (None, true) => DoctorCheck::new(
            ID,
            NAME,
            DoctorStatus::Ok,
            "no upstream certificate failure in the latest gateway run; a proxy is configured",
        )
        .detail(proxy_targets(&report))
        .hint(
            "a configured proxy is not a failure by itself. If upstream requests start failing \
             with certificate errors, check whether the proxy intercepts TLS for these hosts.",
        ),
        (None, false) => DoctorCheck::new(
            ID,
            NAME,
            DoctorStatus::Ok,
            "no upstream certificate failure in the latest gateway run and no proxy configured",
        ),
    }
}

/// Only scheme, host and port; see `proxy_trust` for the redaction rules.
fn proxy_targets(report: &crate::cli::proxy_trust::ProxyReport) -> String {
    report
        .targets
        .iter()
        .map(|target| {
            format!(
                "{} -> {} ({})",
                target.host,
                target.proxy,
                report.source.as_str()
            )
        })
        .collect::<Vec<_>>()
        .join("; ")
}

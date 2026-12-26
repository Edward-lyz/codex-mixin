use codex_mixin::error::TLS_TRUST_HINT;
use codex_mixin::provider::ProviderDefinition;

use crate::cli::commands::doctor::log::latest_tls_trust_failure;
use crate::cli::commands::doctor::{DoctorCheck, DoctorStatus};
use crate::cli::proxy_trust;

/// Reports the proxy policy gateway clients apply to the configured upstreams
/// and whether the current gateway run already rejected an upstream
/// certificate. A TLS-terminating proxy in that path breaks model discovery,
/// speed tests and streaming output at the same time, and the raw error says
/// nothing about the proxy.
pub(super) fn check_upstream_tls_trust(providers: &[ProviderDefinition]) -> DoctorCheck {
    const ID: &str = "upstream_tls_trust";
    const NAME: &str = "Upstream TLS trust";
    let report = proxy_trust::report(providers);
    if let Some(line) = latest_tls_trust_failure() {
        return DoctorCheck::new(
            ID,
            NAME,
            DoctorStatus::Error,
            "the current gateway run rejected an upstream certificate",
        )
        .detail(format!("latest failure: {line}"))
        .hint(TLS_TRUST_HINT);
    }
    if report.in_effect {
        return DoctorCheck::new(
            ID,
            NAME,
            DoctorStatus::Warning,
            format!(
                "a {} proxy is in effect for {} configured upstream host(s)",
                report.source.as_str(),
                report.targets.len()
            ),
        )
        .detail(
            report
                .targets
                .iter()
                .map(|target| format!("{} -> {}", target.host, target.proxy))
                .collect::<Vec<_>>()
                .join("; "),
        )
        .hint(TLS_TRUST_HINT);
    }
    DoctorCheck::new(
        ID,
        NAME,
        DoctorStatus::Ok,
        "no proxy is in effect for the configured upstreams",
    )
}

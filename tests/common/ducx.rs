use std::fs;
use std::path::{Path, PathBuf};

use codex_mixin::provider::{BaiduAuthBridge, ProviderDefinition, ProviderPreset};

pub(super) const CARRIER_LINE: &str = r#"CODEX_MIXIN_DUCX_AUTH_V1={"version":1,"model_token":"fixture-token","custom_header":"fixture-header"}"#;

/// Installs a scripted `ducx` in the managed layout. Every run appends its PID
/// to the returned log, then runs `body`.
pub(super) fn install_ducx(root: &Path, body: &str) -> (PathBuf, PathBuf) {
    let executable = root.join("home/.codex-mixin/ducx/home/.baidu-cx/baidu-cx/bin/ducx");
    fs::create_dir_all(executable.parent().unwrap()).unwrap();
    let log = root.join("ducx-runs.log");
    fs::write(
        &executable,
        format!("#!/bin/sh\necho \"$$\" >> '{}'\n{body}\n", log.display()),
    )
    .unwrap();
    codex_mixin::platform::make_executable(&executable).unwrap();
    (executable, log)
}

pub(super) fn ducx_provider(executable: &Path, base_url: &str) -> ProviderDefinition {
    let mut provider = ProviderPreset::BaiduOneApi.create("baidu-oneapi", "fixture-key");
    provider.base_url = base_url.to_owned();
    provider.quota_url = None;
    provider.request_policy.baidu_auth_bridge = Some(BaiduAuthBridge::DucxLoopback);
    provider.request_policy.ducx_executable = Some(executable.to_owned());
    provider
}

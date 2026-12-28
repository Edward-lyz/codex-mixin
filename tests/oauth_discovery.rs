mod common;

use serde_json::{Value, json};

#[test]
fn retired_business_config_disables_routes_and_preserves_personal_login() {
    use codex_mixin::config::{FailoverRoute, StoredGatewayConfig, load_stored_config_from_path};
    use codex_mixin::provider::{ProviderModel, ProviderPreset};

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let oauth = root.join("mixin/oauth");
    let path = root.join("mixin/config.json");
    std::fs::create_dir_all(&oauth).unwrap();
    let owned = br#"{"auth_method":"gcp","token":{"access_token":"fixture-business","expiry":"2099-01-01T00:00:00Z"}}"#;
    let personal = br#"{"auth_method":"consumer","token":{"access_token":"fixture-personal","expiry":"2099-01-01T00:00:00Z"}}"#;
    std::fs::write(oauth.join("agy-business.json"), owned).unwrap();
    std::fs::write(oauth.join("agy.json"), personal).unwrap();
    let mut legacy = ProviderPreset::Agy.create("work", "");
    legacy.preset_id = Some("agy-business".to_owned());
    legacy.cached_models = vec![ProviderModel {
        id: "legacy-model".to_owned(),
        ..Default::default()
    }];
    legacy.selected_models = vec!["legacy-model".to_owned()];
    let config = StoredGatewayConfig {
        providers: vec![legacy],
        failover_routes: vec![FailoverRoute {
            id: Some("work-route".to_owned()),
            source: "legacy-model-work".to_owned(),
            fallbacks: vec!["official:gpt-5".to_owned()],
        }],
        ..Default::default()
    };
    std::fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
    let loaded = load_stored_config_from_path(&path).unwrap().unwrap();
    assert!(loaded.providers.is_empty());
    assert_eq!(loaded.disabled_routes, ["auto/work-route"]);
    let list = query(root, &["providers", "list", "--json"]);
    let providers = list["providers"].as_array().unwrap();
    assert_eq!(providers.len(), 1, "{list}");
    assert_eq!(providers[0]["id"], "agy", "{list}");
    assert_eq!(
        std::fs::read(oauth.join("agy-business.json")).unwrap(),
        owned
    );
    assert_eq!(std::fs::read(oauth.join("agy.json")).unwrap(), personal);
}

#[test]
fn oauth_is_an_add_preset_with_a_bounded_timeout() {
    let directory = tempfile::tempdir().unwrap();
    let invoke = |args: &[&str]| {
        common::cli(directory.path())
            .arg("--no-tui")
            .args(args)
            .output()
            .unwrap()
    };
    let help = invoke(&["providers", "add", "--help"]);
    assert!(help.status.success());
    let help = String::from_utf8(help.stdout).unwrap();
    assert!(help.contains("openai"));
    assert!(help.contains("--oauth-timeout-seconds"));
    assert!(!invoke(&["providers", "login", "official"]).status.success());
    assert!(
        !invoke(&[
            "providers",
            "add",
            "--preset",
            "openai",
            "--oauth-timeout-seconds",
            "0"
        ])
        .status
        .success()
    );
    let interface = query(directory.path(), &["interface", "--json"]);
    assert!(
        interface["provider_catalog"]
            .get("oauth_providers")
            .is_none()
    );
    assert_eq!(interface["provider_catalog"]["oauth_timeout_seconds"], 120);
    let official = interface["provider_catalog"]["presets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|preset| preset["id"] == "openai")
        .unwrap();
    assert_eq!(official["default_id"], "official");
    assert_eq!(official["auth_mode"], "local_oauth");
    assert_eq!(official["api_key_required"], false);
}
fn query(directory: &std::path::Path, args: &[&str]) -> Value {
    let output = common::cli(directory)
        .args(["--no-tui"])
        .args(args)
        .env("CODEX_GATEWAY_CONFIG", directory.join("mixin/config.json"))
        .env("PATH", "")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn discovers_official_login_without_installation_or_config_writes() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    std::fs::create_dir(root.join("codex")).unwrap();
    let empty = query(root, &["providers", "list", "--json"]);
    assert!(empty["providers"].as_array().unwrap().is_empty());
    std::fs::write(
        root.join("codex/auth.json"),
        serde_json::to_vec(
            &json!({"tokens":{"access_token":"fixture","account_id":"fixture-account"}}),
        )
        .unwrap(),
    )
    .unwrap();
    std::fs::write(root.join("codex/models_cache.json"), serde_json::to_vec(&json!({"models":[{"slug":"future-official","display_name":"Future official","input_modalities":["text"]}]})).unwrap()).unwrap();
    for _ in 0..2 {
        let listed = query(root, &["providers", "list", "--json"]);
        assert_eq!(listed["providers"].as_array().unwrap().len(), 1);
        assert_eq!(listed["providers"][0]["kind"], "official");
        assert_eq!(
            listed["providers"][0]["cached_models"][0]["id"],
            "future-official"
        );
        assert!(listed["codex_install_mode"].is_null());
        assert!(!root.join("mixin/config.json").exists());
        assert!(!root.join("codex/config.toml").exists());
    }
    let status = query(root, &["info", "--json"]);
    assert_eq!(status["configured"], true);
    std::fs::write(
        root.join("codex/auth.json"),
        r#"{"OPENAI_API_KEY":"fixture"}"#,
    )
    .unwrap();
    assert!(
        query(root, &["providers", "list", "--json"])["providers"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    std::fs::create_dir_all(root.join("mixin/oauth")).unwrap();
    std::fs::write(
        root.join("mixin/oauth/official.json"),
        r#"{"tokens":{"access_token":"owned-fixture","account_id":"owned-account"}}"#,
    )
    .unwrap();
    assert_eq!(
        query(root, &["providers", "list", "--json"])["providers"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(!root.join("mixin/config.json").exists());
    let snapshot =
        |account: &str| json!({"codex_mixin_account_id":account,"models":[{"slug":"owned-model"}]});
    std::fs::write(
        root.join("mixin/official-models.json"),
        serde_json::to_vec(&snapshot("another-account")).unwrap(),
    )
    .unwrap();
    let stale = query(root, &["providers", "list", "--json"]);
    assert!(
        stale["providers"][0]["cached_models"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(stale["providers"][0]["readiness"], "degraded");
    std::fs::write(
        root.join("mixin/official-models.json"),
        serde_json::to_vec(&snapshot("owned-account")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        query(root, &["providers", "list", "--json"])["providers"][0]["cached_models"][0]["id"],
        "owned-model"
    );
}

fn fake_jwt(payload: Value) -> String {
    use base64::Engine;
    let header = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(r#"{"alg":"none"}"#);
    let body = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(serde_json::to_vec(&payload).unwrap());
    format!("{header}.{body}.sig")
}

fn write_codex_auth(root: &std::path::Path, account_id: &str, plan: Option<&str>, token: &str) {
    let mut auth_claim = json!({ "chatgpt_account_id": account_id });
    if let Some(plan) = plan {
        auth_claim["chatgpt_plan_type"] = json!(plan);
    }
    let jwt = fake_jwt(json!({
        "exp": 4_102_444_800i64,
        "https://api.openai.com/auth": auth_claim,
    }));
    let access = if token.contains('.') {
        token.to_owned()
    } else {
        jwt.clone()
    };
    std::fs::create_dir_all(root.join("codex")).unwrap();
    std::fs::write(
        root.join("codex/auth.json"),
        serde_json::to_vec(&json!({
            "tokens": {
                "access_token": access,
                "id_token": jwt,
                "account_id": account_id,
            }
        }))
        .unwrap(),
    )
    .unwrap();
}

fn run_cli_ok(root: &std::path::Path, args: &[&str]) -> String {
    let output = common::cli(root)
        .args(["--no-tui"])
        .args(args)
        .env("CODEX_GATEWAY_CONFIG", root.join("mixin/config.json"))
        .env("PATH", "")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "args={args:?}\nstderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn seed_gpt_pro_account(
    root: &std::path::Path,
    account_id: &str,
) -> codex_mixin::provider::ProviderDefinition {
    use codex_mixin::provider::{
        OAuthCredentialSource, ProviderModel, ProviderOAuthBinding, ProviderPreset,
    };

    std::fs::create_dir_all(root.join("mixin/oauth/accounts")).unwrap();
    let mut gpt_pro = ProviderPreset::OpenAi.create("gpt-pro", "GPT Pro");
    gpt_pro.oauth = Some(ProviderOAuthBinding::new(
        OAuthCredentialSource::Account,
        Some(account_id.to_owned()),
    ));
    gpt_pro.cached_models = vec![ProviderModel {
        id: "gpt-5.4".to_owned(),
        ..Default::default()
    }];
    gpt_pro.selected_models = vec!["gpt-5.4".to_owned()];
    std::fs::write(
        root.join("mixin/oauth/accounts/gpt-pro.json"),
        serde_json::to_vec(&json!({
            "tokens": {
                "access_token": fake_jwt(json!({
                    "exp": 4_102_444_800i64,
                    "https://api.openai.com/auth": { "chatgpt_account_id": account_id }
                })),
                "account_id": account_id
            }
        }))
        .unwrap(),
    )
    .unwrap();
    gpt_pro
}

fn find_provider<'a>(list: &'a Value, id: &str) -> &'a Value {
    list["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == id)
        .unwrap()
}

#[test]
fn expired_codex_login_points_to_its_own_recovery_and_recovers_in_place() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    std::fs::create_dir_all(root.join("codex")).unwrap();
    let path = root.join("codex/auth.json");
    let expired = fake_jwt(json!({"exp": 1}));
    // An external refresh token belongs to Codex, including on a workspace
    // login without an account ID. Listing must never try to renew it.
    let fixture = serde_json::to_vec(&json!({"tokens": {
        "access_token": expired,
        "refresh_token": "external-refresh-fixture"
    }}))
    .unwrap();
    std::fs::write(&path, &fixture).unwrap();
    let list = query(root, &["providers", "list", "--json"]);
    let official = find_provider(&list, "official");
    assert_eq!(official["instance_id"], "openai");
    assert_eq!(official["oauth_binding_source"], "external_codex");
    assert_eq!(official["binding_state"], "access_token_expired");
    assert_eq!(official["readiness"], "degraded");
    assert_eq!(official["api_key_configured"], false);
    assert_eq!(
        query(root, &["interface", "--json"])["default_account"]["binding_state"],
        "access_token_expired"
    );
    assert_eq!(
        query(root, &["config", "--json"])["default_openai_provider"]["readiness"],
        "access_token_expired"
    );
    let next = "codex-mixin --no-tui providers reauthorize openai";
    let text = run_cli_ok(root, &["providers", "list"]);
    assert!(text.contains("Codex"));
    assert!(text.contains(next));
    let status = query(root, &["info", "--json"]);
    assert_eq!(status["configured"], true);
    assert_eq!(status["next_command"], next);
    for output in [text, list.to_string()] {
        assert!(!output.contains(&expired));
        assert!(!output.contains("external-refresh-fixture"));
    }
    assert_eq!(std::fs::read(&path).unwrap(), fixture);
    assert!(!root.join("mixin/config.json").exists());

    std::fs::write(&path, r#"{"tokens":{"access_token":"renewed-fixture"}}"#).unwrap();
    let restored = query(root, &["providers", "list", "--json"]);
    assert_eq!(
        find_provider(&restored, "official")["binding_state"],
        "ready"
    );
    assert!(!run_cli_ok(root, &["providers", "list"]).contains(next));
}

#[test]
fn named_openai_login_distinguishes_missing_expired_and_renewable_credentials() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    write_codex_auth(root, "acct-a", None, "token-a");
    let provider = seed_gpt_pro_account(root, "acct-b");
    let config = codex_mixin::config::StoredGatewayConfig {
        providers: vec![provider],
        ..Default::default()
    };
    let saved = serde_json::to_vec(&config).unwrap();
    std::fs::write(root.join("mixin/config.json"), &saved).unwrap();
    let path = root.join("mixin/oauth/accounts/gpt-pro.json");
    let mut login = json!({"tokens":{"account_id":"acct-b","access_token":""}});
    std::fs::write(&path, login.to_string()).unwrap();
    let missing = query(root, &["providers", "list", "--json"]);
    assert_eq!(
        find_provider(&missing, "gpt-pro")["binding_state"],
        "credential_missing"
    );

    // Inside the proactive renewal window, a login without a refresh token
    // must remain usable until the bearer actually expires.
    login["tokens"]["access_token"] = json!(fake_jwt(json!({
        "exp": chrono::Utc::now().timestamp() + 120
    })));
    let live = login.to_string();
    std::fs::write(&path, &live).unwrap();
    let list = query(root, &["providers", "list", "--json"]);
    let named = find_provider(&list, "gpt-pro");
    assert_eq!(named["binding_state"], "ready");
    assert_eq!(named["readiness"], "healthy");
    assert_eq!(named["readiness_issues"], json!([]));
    assert_eq!(named["api_key_configured"], true);
    assert!(!run_cli_ok(root, &["providers", "list"]).contains("reauthorize gpt-pro"));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), live);

    login["tokens"]["access_token"] = json!(fake_jwt(json!({"exp": 1})));
    std::fs::write(&path, login.to_string()).unwrap();
    let list = query(root, &["providers", "list", "--json"]);
    assert_eq!(find_provider(&list, "official")["binding_state"], "ready");
    let named = find_provider(&list, "gpt-pro");
    assert_eq!(named["binding_state"], "access_token_expired");
    assert_eq!(named["readiness_issues"], json!(["access_token_expired"]));
    assert_eq!(named["api_key_configured"], false);
    assert_eq!(named["readiness"], "degraded");
    assert!(
        named["available_actions"]
            .as_array()
            .unwrap()
            .contains(&json!("reauth"))
    );
    let text = run_cli_ok(root, &["providers", "list"]);
    assert!(text.contains("codex-mixin --no-tui providers reauthorize gpt-pro"));
    assert!(!text.contains("reauthorize official"));

    login["tokens"]["refresh_token"] = json!("owned-refresh-fixture");
    let renewable = login.to_string();
    std::fs::write(&path, &renewable).unwrap();
    let list = query(root, &["providers", "list", "--json"]);
    let named = find_provider(&list, "gpt-pro");
    assert_eq!(named["binding_state"], "ready");
    assert_eq!(named["readiness"], "healthy");
    assert_eq!(named["api_key_configured"], true);
    assert!(!list.to_string().contains("owned-refresh-fixture"));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), renewable);
    assert_eq!(
        std::fs::read(root.join("mixin/config.json")).unwrap(),
        saved
    );
}

#[test]
fn codex_primary_switches_between_existing_account_and_auto_adopted_account() {
    use codex_mixin::config::StoredGatewayConfig;
    use codex_mixin::provider::{
        DefaultOpenAiAccount, OAuthCredentialSource, ProviderOAuthBinding, ProviderPreset,
    };

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    std::fs::create_dir_all(root.join("codex")).unwrap();

    // Seed stored config with an adopted ExternalCodex account A (`openai`)
    // and an independent Mixin-owned OAuth account B (`gpt-pro`).
    let mut openai_a = ProviderPreset::OpenAi.create("openai", "");
    openai_a.oauth = Some(ProviderOAuthBinding::new(
        OAuthCredentialSource::ExternalCodex,
        Some("acct-a".to_owned()),
    ));
    let gpt_pro = seed_gpt_pro_account(root, "acct-b");
    let stored = StoredGatewayConfig {
        default_openai_account: Some(DefaultOpenAiAccount::new("openai")),
        providers: vec![openai_a, gpt_pro],
        ..Default::default()
    };
    std::fs::write(
        root.join("mixin/config.json"),
        serde_json::to_vec_pretty(&stored).unwrap(),
    )
    .unwrap();

    // 1) Codex signed into A: `openai` is primary (`official` row).
    write_codex_auth(root, "acct-a", Some("plus"), "token-a");
    let list_a = query(root, &["providers", "list", "--json"]);
    let rows_a = list_a["providers"].as_array().unwrap();
    assert_eq!(rows_a.len(), 2, "{list_a}");
    assert_eq!(rows_a[0]["kind"], "official");
    assert_eq!(rows_a[0]["instance_id"], "openai");
    assert_eq!(rows_a[0]["codex_primary_account"], true);
    assert_eq!(
        find_provider(&list_a, "gpt-pro")["codex_primary_account"],
        false
    );

    assert_independent_primary_switch(root);

    // 3) Codex switches to unseen account C (team plan): C is auto-adopted
    //    silently without prompting, while `gpt-pro` drops the primary badge
    //    and remains healthy.
    write_codex_auth(root, "acct-c", Some("team"), "token-c");
    let list_c = query(root, &["providers", "list", "--json"]);
    let rows_c = list_c["providers"].as_array().unwrap();
    assert_eq!(rows_c.len(), 3, "{list_c}");
    assert_eq!(rows_c[0]["kind"], "official");
    assert_eq!(rows_c[0]["instance_id"], "openai-team");
    assert_eq!(rows_c[0]["codex_primary_account"], true);
    let row_pro_c = find_provider(&list_c, "gpt-pro");
    assert_eq!(row_pro_c["codex_primary_account"], false);
    assert_eq!(row_pro_c["readiness"], "healthy");

    // 4) Codex switches back to A: existing `openai` re-activates without
    //    creating a duplicate provider.
    write_codex_auth(root, "acct-a", Some("plus"), "token-a-2");
    let list_back = query(root, &["providers", "list", "--json"]);
    let rows_back = list_back["providers"].as_array().unwrap();
    assert_eq!(rows_back.len(), 2, "{list_back}");
    assert_eq!(rows_back[0]["kind"], "official");
    assert_eq!(rows_back[0]["instance_id"], "openai");
    assert_eq!(rows_back[0]["codex_primary_account"], true);
    assert_eq!(rows_back[0]["binding_state"], "ready");
}

fn assert_independent_primary_switch(root: &std::path::Path) {
    // 2) Codex switches to B (already present as Mixin-owned `gpt-pro`):
    //    `gpt-pro` passively gets `codex_primary_account: true` while keeping
    //    its `account` credential source, and `openai` stays offline/degraded.
    write_codex_auth(root, "acct-b", Some("pro"), "token-b");
    let list_b = query(root, &["providers", "list", "--json"]);
    assert_eq!(list_b["providers"].as_array().unwrap().len(), 2, "{list_b}");
    let row_pro = find_provider(&list_b, "gpt-pro");
    assert_eq!(row_pro["codex_primary_account"], true);
    assert_eq!(row_pro["oauth_binding_source"], "account");
    assert_eq!(row_pro["binding_state"], "ready");
    let row_a = find_provider(&list_b, "openai");
    assert_eq!(row_a["codex_primary_account"], false);
    assert_eq!(row_a["oauth_binding_source"], "external_codex");
    assert_eq!(row_a["binding_state"], "account_changed");
    assert_eq!(row_a["readiness"], "degraded");
    let hints = run_cli_ok(root, &["providers", "list"]);
    assert!(hints.contains("providers reauthorize openai"));
    assert!(!hints.contains("providers reauthorize gpt-pro"));
    assert!(!hints.contains("providers reauthorize official"));

    // The external login expiring cannot invalidate B's independent login
    // or make A look like it can be restored by renewing B's token.
    write_codex_auth(root, "acct-b", Some("pro"), &fake_jwt(json!({"exp": 1})));
    let switched = query(root, &["providers", "list", "--json"]);
    assert_eq!(
        find_provider(&switched, "gpt-pro")["binding_state"],
        "ready"
    );
    assert_eq!(
        find_provider(&switched, "openai")["binding_state"],
        "account_changed"
    );
}

#[test]
fn removing_primary_suppresses_current_session_only_and_heals_legacy_tombstone() {
    use codex_mixin::config::StoredGatewayConfig;
    use codex_mixin::provider::DefaultOpenAiAccount;

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    std::fs::create_dir_all(root.join("codex")).unwrap();

    // Start with Codex signed into A and an independent `gpt-pro` (acct-b).
    write_codex_auth(root, "acct-a", Some("plus"), "token-a");
    let gpt_pro = seed_gpt_pro_account(root, "acct-b");
    let stored = StoredGatewayConfig {
        providers: vec![gpt_pro],
        ..Default::default()
    };
    std::fs::write(
        root.join("mixin/config.json"),
        serde_json::to_vec_pretty(&stored).unwrap(),
    )
    .unwrap();

    // First remove the active primary A (`official`).
    let _ = run_cli_ok(root, &["providers", "remove", "official"]);

    // While Codex stays on A, A stays suppressed and does not resurrect.
    let suppressed_list = query(root, &["providers", "list", "--json"]);
    let rows = suppressed_list["providers"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{suppressed_list}");
    assert_eq!(rows[0]["id"], "gpt-pro");
    assert_eq!(rows[0]["codex_primary_account"], false);

    // Switching Codex to B clears suppression and marks `gpt-pro` as primary.
    write_codex_auth(root, "acct-b", Some("pro"), "token-b");
    let list_b = query(root, &["providers", "list", "--json"]);
    let rows_b = list_b["providers"].as_array().unwrap();
    assert_eq!(rows_b.len(), 1, "{list_b}");
    assert_eq!(rows_b[0]["id"], "gpt-pro");
    assert_eq!(rows_b[0]["codex_primary_account"], true);

    // Commit B's active state via an unrelated read-write cycle (enable gpt-pro)
    // so the cleared suppression is persisted just like the gateway watcher does.
    let _ = run_cli_ok(root, &["providers", "enable", "gpt-pro"]);

    // Switching Codex back to A re-adopts A cleanly instead of keeping it blocked.
    write_codex_auth(root, "acct-a", Some("plus"), "token-a-back");
    let list_a_again = query(root, &["providers", "list", "--json"]);
    let rows_a_again = list_a_again["providers"].as_array().unwrap();
    assert_eq!(rows_a_again.len(), 2, "{list_a_again}");
    assert_eq!(rows_a_again[0]["kind"], "official");
    assert_eq!(rows_a_again[0]["codex_primary_account"], true);

    // Legacy v1.0.8 tombstone (`suppressed: true`, `suppressed_account_id: None`)
    // self-heals automatically once a concrete Codex account is observed.
    let mut legacy_tombstone = DefaultOpenAiAccount::new("openai");
    legacy_tombstone.suppress();
    let mut legacy_cfg =
        codex_mixin::config::load_stored_config_from_path(&root.join("mixin/config.json"))
            .unwrap()
            .unwrap();
    legacy_cfg.providers.retain(|p| p.id != "openai");
    legacy_cfg.default_openai_account = Some(legacy_tombstone);
    codex_mixin::config::save_stored_config_to_path(&root.join("mixin/config.json"), &legacy_cfg)
        .unwrap();
    let healed = query(root, &["providers", "list", "--json"]);
    let healed_rows = healed["providers"].as_array().unwrap();
    assert_eq!(healed_rows.len(), 2, "{healed}");
    assert_eq!(healed_rows[0]["kind"], "official");
    assert_eq!(healed_rows[0]["codex_primary_account"], true);
}

#[test]
fn codex_signout_detaches_primary_while_preserving_independent_account() {
    use codex_mixin::config::StoredGatewayConfig;
    use codex_mixin::provider::DefaultOpenAiAccount;

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    std::fs::create_dir_all(root.join("codex")).unwrap();

    let gpt_pro = seed_gpt_pro_account(root, "acct-b");
    let stored = StoredGatewayConfig {
        default_openai_account: Some(DefaultOpenAiAccount::new("gpt-pro")),
        providers: vec![gpt_pro],
        ..Default::default()
    };
    std::fs::write(
        root.join("mixin/config.json"),
        serde_json::to_vec_pretty(&stored).unwrap(),
    )
    .unwrap();

    // Codex signs out (API-key-only file).
    std::fs::write(
        root.join("codex/auth.json"),
        r#"{"OPENAI_API_KEY":"sk-only"}"#,
    )
    .unwrap();
    let listed = query(root, &["providers", "list", "--json"]);
    let rows = listed["providers"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{listed}");
    assert_eq!(rows[0]["id"], "gpt-pro");
    assert_eq!(rows[0]["codex_primary_account"], false);
    assert_eq!(rows[0]["readiness"], "healthy");
}

#[test]
fn named_login_with_conflicting_workspace_claims_does_not_borrow_the_active_account() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    write_codex_auth(root, "team-fixture", None, "token");
    let owned = seed_gpt_pro_account(root, "personal-fixture");
    let config = codex_mixin::config::StoredGatewayConfig {
        providers: vec![owned],
        ..Default::default()
    };
    let saved = serde_json::to_vec(&config).unwrap();
    std::fs::write(root.join("mixin/config.json"), &saved).unwrap();
    let path = root.join("mixin/oauth/accounts/gpt-pro.json");
    let workspace = |id: &str, user: &str| {
        fake_jwt(json!({
            "exp": 4_102_444_800i64,
            "https://api.openai.com/auth": { "chatgpt_account_id": id, "chatgpt_user_id": user }
        }))
    };
    let personal = workspace("personal-fixture", "first-user");
    let team = workspace("team-fixture", "first-user");
    // With no explicit ID, the ID token still binds the original workspace.
    let mixed = json!({"tokens":{"id_token":personal,"access_token":team}}).to_string();
    std::fs::write(&path, &mixed).unwrap();
    let list = query(root, &["providers", "list", "--json"]);
    assert_eq!(find_provider(&list, "official")["binding_state"], "ready");
    let row = find_provider(&list, "gpt-pro");
    assert_eq!(row["codex_primary_account"], false);
    assert_eq!(row["binding_state"], "unreadable");
    assert_eq!(row["readiness"], "degraded");
    assert_eq!(row["api_key_configured"], false);
    assert!(!list.to_string().contains(&personal));
    assert!(!list.to_string().contains(&team));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), mixed);

    // A shared workspace does not make two users' tokens interchangeable.
    let different_user = json!({"tokens":{
        "account_id":"personal-fixture", "id_token":personal,
        "access_token":workspace("personal-fixture", "second-user")
    }})
    .to_string();
    std::fs::write(&path, &different_user).unwrap();
    let list = query(root, &["providers", "list", "--json"]);
    assert_eq!(
        find_provider(&list, "gpt-pro")["binding_state"],
        "unreadable"
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), different_user);

    // A valid explicit workspace can have an old ID token after a switch.
    // The actual access token must agree with the selected workspace.
    let current = json!({"tokens":{
        "account_id":"personal-fixture", "id_token":team, "access_token":personal
    }})
    .to_string();
    std::fs::write(&path, &current).unwrap();
    let list = query(root, &["providers", "list", "--json"]);
    assert_eq!(find_provider(&list, "gpt-pro")["binding_state"], "ready");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), current);

    let restored = json!({"tokens":{"access_token":personal}}).to_string();
    std::fs::write(&path, &restored).unwrap();
    let list = query(root, &["providers", "list", "--json"]);
    assert_eq!(find_provider(&list, "gpt-pro")["binding_state"], "ready");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), restored);
    assert_eq!(
        std::fs::read(root.join("mixin/config.json")).unwrap(),
        saved
    );
}

use super::*;
use std::fs;
use std::path::PathBuf;

const ID: &str = "scoped-attempt-fixture";

fn manifest() -> Value {
    json!({
        "schema_version": 2,
        "plugin_api": {"major":1,"min_minor":0,"max_minor":0},
        "id": ID,
        "name": "Scoped attempt fixture",
        "version": "1.0.0",
        "description": "Observes one attempt usage field",
        "kinds": ["observer"],
        "runtime": {"kind":"declarative"},
        "requires": ["extensions.plan@1", "observe.attempt@1"],
        "extensions": [{
            "id": "sample",
            "type": "subscription@1",
            "event": "attempt.finished",
            "fields": ["usage.input_tokens"]
        }]
    })
}

async fn reject(root: &Path, args: &[&str], reason: &str) {
    let output = common::tokio_cli(root)
        .arg("--no-tui")
        .args(args)
        .output()
        .await
        .unwrap();
    assert!(!output.status.success(), "{args:?} accepted");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains(reason), "{stderr}");
}

#[tokio::test]
async fn source_and_revision_bound_plan_survives_only_approved_upgrades() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let source = root.join("bundle");
    fs::create_dir(&source).unwrap();
    let write_manifest = |manifest: &Value| {
        fs::write(source.join("mixin-plugin.json"), manifest.to_string()).unwrap();
    };
    let source_arg = source.to_str().unwrap();
    let staged_args = ["plugin", "plan", source_arg, "--json"];
    let update_args = ["plugin", "update", ID, "--json"];
    let update_plan_args = ["plugin", "plan", "--update", ID, "--json"];
    let registry = root.join("native-plugins");
    let read_receipt = || {
        let state: Value =
            serde_json::from_slice(&fs::read(registry.join("state.json")).unwrap()).unwrap();
        state["plugins"][ID]["plan"].clone()
    };
    let mut manifest = manifest();
    write_manifest(&manifest);
    let plan = run_cli_json(root, &staged_args, &[]).await;
    assert!(!registry.exists(), "preview must not write installed state");
    assert_eq!(plan["executed"], false);
    assert_eq!(plan["id"], ID);
    assert_eq!(plan["scopes"], plan["added"]);
    assert_eq!(plan["added"][0]["scope_id"], "sample");
    let digest = plan["plan_digest"].as_str().unwrap();
    assert_eq!(digest.len(), 64);
    let install = [
        "plugin",
        "install",
        source_arg,
        "--grant",
        "extensions.plan@1",
        "--grant",
        "observe.attempt@1",
        "--json",
    ];
    reject(root, &install, "--approve-plan").await;
    let install = [&install[..], &["--approve-plan", digest]].concat();
    reject(root, &install, "--grant-scope").await;
    let install = [&install[..], &["--grant-scope", "sample"]].concat();
    fs::write(source.join("payload.txt"), "different package contents").unwrap();
    reject(root, &install, "stale_plan").await;
    fs::remove_file(source.join("payload.txt")).unwrap();
    let installed = run_cli_json(root, &install, &[]).await;
    assert_eq!(installed["version"], "1.0.0");
    let receipt = read_receipt();
    assert_eq!(receipt["plan_digest"], digest);
    assert!(!receipt["namespace"].as_str().unwrap().is_empty());

    manifest["version"] = json!("1.1.0");
    write_manifest(&manifest);
    let updated = run_cli_json(root, &update_args, &[]).await;
    assert_eq!(updated["version"], "1.1.0");
    assert_eq!(read_receipt()["namespace"], receipt["namespace"]);

    // Same capabilities and same registration ID, but a new data field.
    manifest["version"] = json!("1.2.0");
    manifest["extensions"][0]["fields"] = json!(["usage.input_tokens", "usage.output_tokens"]);
    write_manifest(&manifest);
    reject(root, &update_args, "--approve-plan").await;
    let plan = run_cli_json(root, &update_plan_args, &[]).await;
    assert_eq!(plan["removed"][0]["scope_id"], "sample");
    assert_eq!(plan["added"][0]["scope_id"], "sample");
    let approve = |plan: &Value| {
        update_args
            .iter()
            .chain(&[
                "--approve-plan",
                plan["plan_digest"].as_str().unwrap(),
                "--grant-scope",
                "sample",
            ])
            .map(|arg| (*arg).to_owned())
            .collect::<Vec<_>>()
    };
    let before_disable = approve(&plan);
    run_cli_json(root, &["plugin", "disable", ID, "--json"], &[]).await;
    let stale = before_disable
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>();
    reject(root, &stale, "stale_plan").await;
    let plan = run_cli_json(root, &update_plan_args, &[]).await;
    let approved = approve(&plan);
    let approved = approved.iter().map(String::as_str).collect::<Vec<_>>();
    let updated = run_cli_json(root, &approved, &[]).await;
    assert_eq!(updated["version"], "1.2.0");
    assert_eq!(updated["enabled"], false);
    assert_eq!(read_receipt()["namespace"], receipt["namespace"]);
    run_cli_json(root, &["plugin", "enable", ID, "--json"], &[]).await;
    fs::write(
        registry.join("installed").join(ID).join("payload.txt"),
        "installed directory no longer matches the approval",
    )
    .unwrap();
    reject(
        root,
        &["plugin", "status", "--json"],
        "plan receipt is stale",
    )
    .await;
}

fn replacement_sources(root: &Path) -> (PathBuf, PathBuf) {
    let original = root.join("private-original");
    let other = root.join("private-candidate");
    for (dir, version) in [(&original, "1.0.0"), (&other, "2.0.0")] {
        fs::create_dir(dir).unwrap();
        let manifest = json!({
            "schema_version":1, "id":ID, "name":"Same ID", "version":version,
            "description":"Source fixture", "kinds":["middleware"],
            "runtime":{"kind":"declarative"},
            "settings_schema":[
                {"key":"label","label":"Label","kind":"text","default":"fresh"},
                {"key":"session","label":"Session","kind":"secret"}
            ]
        });
        fs::write(dir.join("mixin-plugin.json"), manifest.to_string()).unwrap();
    }
    (original, other)
}

#[tokio::test]
async fn legacy_update_check_settles_after_installing_a_same_version_change() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let (source, _) = replacement_sources(root);
    let payload = source.join("payload.txt");
    fs::write(&payload, "first").unwrap();
    run_cli_json(
        root,
        &["plugin", "install", source.to_str().unwrap(), "--json"],
        &[],
    )
    .await;
    let check = ["plugin", "update-check", ID, "--json"];
    let registry = root.join("native-plugins/state.json");
    let state = fs::read(&registry).unwrap();
    assert!(serde_json::from_slice::<Value>(&state).unwrap()["plugins"][ID]["plan"].is_null());
    let initial = run_cli_json(root, &check, &[]).await;
    assert_eq!(initial["status"], "current");
    assert_eq!(initial["executed"], false);

    fs::write(&payload, "second").unwrap();
    let pending = run_cli_json(root, &check, &[]).await;
    assert_eq!(pending["status"], "candidate");
    assert_eq!(pending["installed_version"], "1.0.0");
    assert_eq!(pending["candidate"]["version"], "1.0.0");
    assert_eq!(fs::read(&registry).unwrap(), state);
    let installed = root
        .join("native-plugins/installed")
        .join(ID)
        .join("payload.txt");
    assert_eq!(fs::read_to_string(&installed).unwrap(), "first");
    run_cli_json(root, &["plugin", "update", ID, "--json"], &[]).await;
    assert_eq!(fs::read_to_string(&installed).unwrap(), "second");
    let after = fs::read(&registry).unwrap();
    assert!(serde_json::from_slice::<Value>(&after).unwrap()["plugins"][ID]["plan"].is_null());
    let settled = run_cli_json(root, &check, &[]).await;
    assert_eq!(settled["status"], "current");
    assert_eq!(settled["executed"], false);
    assert_eq!(fs::read(&registry).unwrap(), after);

    #[cfg(unix)]
    {
        // Identical files at a new source still need review.
        let moved = root.join("moved");
        fs::rename(&source, &moved).unwrap();
        std::os::unix::fs::symlink(&moved, &source).unwrap();
        assert_eq!(run_cli_json(root, &check, &[]).await["status"], "candidate");
        assert_eq!(fs::read(&registry).unwrap(), after);
    }
}

#[tokio::test]
async fn replacing_a_plugin_from_another_directory_requires_a_current_plan() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let (original, other) = replacement_sources(root);
    let install = ["plugin", "install", original.to_str().unwrap(), "--json"];
    run_cli_json(root, &install, &[]).await;
    run_cli_json(
        root,
        &[
            "plugin",
            "config",
            "set",
            "--id",
            ID,
            "--values-json",
            r#"{"label":"private-label"}"#,
            "--json",
        ],
        &[],
    )
    .await;
    let other = other.to_str().unwrap();
    let review = ["plugin", "plan", other, "--json"];
    let stale = run_cli_json(root, &review, &[]).await;
    run_cli_json(root, &["plugin", "disable", ID, "--json"], &[]).await;
    let registry = root.join("native-plugins/state.json");
    let state = fs::read(&registry).unwrap();
    let denied = run_cli_output(
        root,
        &["--json-errors", "plugin", "install", other, "--json"],
        &[],
    )
    .await;
    assert!(!denied.status.success());
    let stderr = String::from_utf8(denied.stderr).unwrap();
    let error: Value = serde_json::from_str(stderr.lines().last().unwrap()).unwrap();
    assert_eq!(error["error"]["code"], "permission_denied");
    assert_eq!(error["error"]["stage"], "approval");
    assert_eq!(error["error"]["committed"], false);
    assert!(stderr.contains(&format!("plugin source {ID}")));
    assert!(stderr.contains("plugin plan SOURCE") && stderr.contains("--approve-plan"));
    assert!(!stderr.contains("private-"));
    let mut replace = [
        "plugin",
        "install",
        other,
        "--approve-plan",
        stale["plan_digest"].as_str().unwrap(),
        "--json",
    ];
    reject(root, &replace, "stale_plan").await;
    assert_eq!(fs::read(&registry).unwrap(), state);
    let source = run_cli_json(root, &["plugin", "source", ID, "--json"], &[]).await;
    assert_eq!(source["version"], "1.0.0");

    // Reinstalling from the original directory still preserves the user's choices.
    assert_eq!(run_cli_json(root, &install, &[]).await["enabled"], false);
    let config = ["plugin", "config", "get", ID, "--json"];
    assert_eq!(
        run_cli_json(root, &config, &[]).await["values"]["label"],
        "private-label"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        // A new spelling of the original source is safe. Moving the old name to
        // another directory must not make that directory the trusted source.
        let alias = root.join("alias");
        symlink(&original, &alias).unwrap();
        let via_alias = ["plugin", "install", alias.to_str().unwrap(), "--json"];
        assert_eq!(
            run_cli_json(root, &via_alias, &[]).await["version"],
            "1.0.0"
        );
        let before = fs::read(&registry).unwrap();
        fs::rename(&original, root.join("moved-original")).unwrap();
        symlink(other, &original).unwrap();
        reject(root, &["plugin", "install", other], "--approve-plan").await;
        reject(root, &install, "--approve-plan").await;
        assert_eq!(fs::read(&registry).unwrap(), before);
        assert_eq!(
            run_cli_json(root, &config, &[]).await["values"]["label"],
            "private-label"
        );
        assert_eq!(
            run_cli_json(root, &["plugin", "source", ID, "--json"], &[]).await["version"],
            "1.0.0"
        );
    }
    let plan = run_cli_json(root, &review, &[]).await;
    replace[4] = plan["plan_digest"].as_str().unwrap();
    let replaced = run_cli_json(root, &replace, &[]).await;
    assert_eq!(replaced["version"], "2.0.0");
    assert_eq!(replaced["enabled"], false);
    assert_eq!(
        run_cli_json(root, &config, &[]).await["values"]["label"],
        "fresh"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn source_replacement_rechecks_credentials_when_it_gets_the_commit_lock() {
    use codex_mixin::plugin_host::{lock_state, update_plugin_secrets};
    use std::os::unix::fs::PermissionsExt;
    use std::process::Stdio;

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let (original, other) = replacement_sources(root);
    let install = ["plugin", "install", original.to_str().unwrap(), "--json"];
    let old = run_cli_json(root, &install, &[]).await;
    let other = other.to_str().unwrap();
    let plan = run_cli_json(root, &["plugin", "plan", other, "--json"], &[]).await;
    let store = root.join("native-plugins");
    let before = fs::read(store.join("state.json")).unwrap();
    let writer = lock_state(&store).unwrap();
    // lock_state restores 0600 before blocking. Use the owner-only mode change
    // on this empty fixture lock to wait until install has passed preflight.
    writer
        .set_permissions(fs::Permissions::from_mode(0o700))
        .unwrap();
    let child = common::tokio_cli(root)
        .args([
            "--no-tui",
            "--json-errors",
            "plugin",
            "install",
            other,
            "--approve-plan",
            plan["plan_digest"].as_str().unwrap(),
            "--json",
        ])
        .kill_on_drop(true)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while writer.metadata().unwrap().permissions().mode() & 0o100 != 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("install reached the registry lock");
    // A v1 secret-only configuration write leaves the registry record unchanged.
    update_plugin_secrets(&store, ID, |values| {
        values.insert("session".into(), "synthetic-session".into());
        true
    })
    .unwrap();
    drop(writer);
    let output = child.wait_with_output().await.unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(!stderr.contains("synthetic-session"));
    let report: Value = serde_json::from_str(stderr.lines().last().unwrap()).unwrap();
    assert_eq!(report["error"]["code"], "permission_denied");
    assert_eq!(report["error"]["stage"], "approval");
    assert_eq!(report["error"]["committed"], false);
    assert!(stderr.contains("credential-bearing"));
    assert_eq!(fs::read(store.join("state.json")).unwrap(), before);
    let source = run_cli_json(root, &["plugin", "source", ID, "--json"], &[]).await;
    assert_eq!(source["source"], old["source"]);
    assert_eq!(source["version"], old["version"]);
    let config = ["plugin", "config", "get", ID, "--json"];
    let saved = run_cli_json(root, &config, &[]).await;
    assert_eq!(saved["configured_secrets"], json!(["session"]));
    run_cli_json(root, &install, &[]).await;
    assert_eq!(run_cli_json(root, &config, &[]).await, saved);
}

#[tokio::test]
async fn update_restores_only_the_missing_approved_bundle() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let source = root.join("bundle");
    fs::create_dir(&source).unwrap();
    let mut manifest = manifest();
    manifest["settings_schema"] = json!([{"key":"label","label":"Label","kind":"text"}]);
    fs::write(source.join("mixin-plugin.json"), manifest.to_string()).unwrap();
    let source_arg = source.to_str().unwrap();
    let plan = run_cli_json(root, &["plugin", "plan", source_arg, "--json"], &[]).await;
    run_cli_json(
        root,
        &[
            "plugin",
            "install",
            source_arg,
            "--approve-plan",
            plan["plan_digest"].as_str().unwrap(),
            "--grant",
            "extensions.plan@1",
            "--grant",
            "observe.attempt@1",
            "--grant-scope",
            "sample",
            "--json",
        ],
        &[],
    )
    .await;
    run_cli_json(
        root,
        &[
            "plugin",
            "config",
            "set",
            "--id",
            ID,
            "--values-json",
            r#"{"label":"custom"}"#,
            "--json",
        ],
        &[],
    )
    .await;
    let registry = root.join("native-plugins");
    let installed = registry.join("installed").join(ID);
    let update = ["plugin", "update", ID, "--json"];
    let state = fs::read(registry.join("state.json")).unwrap();
    let generation = fs::read(registry.join("generation")).unwrap();
    fs::rename(&installed, root.join("lost")).unwrap();
    reject(
        root,
        &["plugin", "status", "--json"],
        &format!("plugin update {ID}"),
    )
    .await;

    let restored = run_cli_json(root, &update, &[]).await;
    assert_eq!(restored["enabled"], true);
    assert_eq!(restored["manifest"]["id"], ID);
    let events = run_cli_json(root, &["plugin", "logs", ID, "--json"], &[]).await;
    assert_eq!(
        events.as_array().unwrap().last().unwrap()["stage"],
        "restored"
    );
    assert_eq!(fs::read(registry.join("state.json")).unwrap(), state);
    assert_ne!(fs::read(registry.join("generation")).unwrap(), generation);
    let config = run_cli_json(root, &["plugin", "config", "get", ID, "--json"], &[]).await;
    assert_eq!(config["values"]["label"], "custom");

    let disabled = run_cli_json(root, &["plugin", "disable", ID, "--json"], &[]).await;
    let state = fs::read(registry.join("state.json")).unwrap();
    let generation = fs::read(registry.join("generation")).unwrap();
    fs::rename(&installed, root.join("lost-disabled")).unwrap();
    fs::write(source.join("extra.txt"), "changed package").unwrap();
    reject(root, &update, "stale_plan").await;
    assert!(!installed.exists());
    assert_eq!(fs::read(registry.join("state.json")).unwrap(), state);
    assert_eq!(fs::read(registry.join("generation")).unwrap(), generation);
    fs::remove_file(source.join("extra.txt")).unwrap();
    assert_eq!(run_cli_json(root, &update, &[]).await, disabled);
    let status = run_cli_json(root, &["plugin", "status", "--json"], &[]).await;
    assert_eq!(status["plugins"], json!([disabled]));

    // An existing package with changed files still fails closed.
    fs::write(installed.join("extra.txt"), "changed locally").unwrap();
    reject(root, &update, "plan receipt is stale").await;
    assert_eq!(
        fs::read_to_string(installed.join("extra.txt")).unwrap(),
        "changed locally"
    );
}

#[tokio::test]
async fn market_preview_selects_and_binds_negotiated_artifact_and_index() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let modern = manifest();
    let mut legacy = modern.clone();
    legacy["schema_version"] = json!(1);
    legacy.as_object_mut().unwrap().remove("extensions");
    let legacy = Arc::new(build_tar_gz(&[(
        "mixin-plugin.json",
        legacy.to_string().as_bytes(),
    )]));
    let modern = Arc::new(build_tar_gz(&[(
        "mixin-plugin.json",
        modern.to_string().as_bytes(),
    )]));
    let legacy_digest = sha256_hex(&legacy);
    let modern_digest = sha256_hex(&modern);
    let index = Arc::new(Mutex::new(Value::Null));
    let app = Router::new()
        .route(
            "/index/{index_name}",
            get({
                let index = Arc::clone(&index);
                move || {
                    let index = index.lock().unwrap().clone();
                    async move { Json(index) }
                }
            }),
        )
        .route(
            "/legacy.tar.gz",
            get(move || {
                let data = (*legacy).clone();
                async move { data }
            }),
        )
        .route(
            "/modern.tar.gz",
            get(move || {
                let data = (*modern).clone();
                async move { data }
            }),
        );
    let addr = spawn_router(app).await;
    *index.lock().unwrap() = json!({
        "schema_version": 1,
        "plugins": [{
            "id": ID, "name": "Fixture", "version": "1.0.0", "description": "Dual artifact",
            "kinds": [], "runtime": "declarative",
            "download_url": format!("http://{addr}/legacy.tar.gz"), "sha256": legacy_digest,
            "negotiated": {
                "version": "1.0.0", "download_url": format!("http://{addr}/modern.tar.gz"),
                "sha256": modern_digest
            }
        }]
    });
    let original = format!("http://{addr}/index/original");
    let mirror = format!("http://{addr}/index/mirror");
    let env = "CODEX_MIXIN_PLUGIN_MARKET_URL";
    let direct = tempfile::tempdir().unwrap();
    let archive = format!("http://{addr}/legacy.tar.gz");
    run_cli_json(
        direct.path(),
        &["plugin", "install", &archive, "--json"],
        &[],
    )
    .await;
    let check = run_cli_json(
        direct.path(),
        &["plugin", "update-check", ID, "--json"],
        &[],
    )
    .await;
    assert_eq!(check["status"], "current");
    assert_eq!(check["executed"], false);
    let compatible = run_cli_json(
        root,
        &["plugin", "install", ID, "--json"],
        &[(env, &original)],
    )
    .await;
    assert_eq!(compatible["manifest"]["schema_version"], 1);
    let registry = root.join("native-plugins/state.json");
    let state: Value = serde_json::from_slice(&fs::read(&registry).unwrap()).unwrap();
    let legacy_namespace = &state["plugins"][ID]["plan"]["namespace"];
    assert!(legacy_namespace.is_string());
    // Identical ID, version and bytes from a different index still replace the source.
    let switched = run_cli_output(root, &["plugin", "install", ID], &[(env, &mirror)]).await;
    assert!(!switched.status.success());
    assert!(String::from_utf8_lossy(&switched.stderr).contains("--approve-plan"));
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(&registry).unwrap()).unwrap(),
        state
    );
    let args = ["plugin", "plan", ID, "--json"];
    let plan = run_cli_json(root, &args, &[(env, &original)]).await;
    assert_eq!(plan["schema_version"], 2);
    assert_eq!(plan["artifact"]["negotiated"], true);
    let digest = plan["plan_digest"].as_str().unwrap();
    assert_ne!(
        run_cli_json(root, &args, &[(env, &mirror)]).await["plan_digest"],
        digest
    );
    let install = [
        "plugin",
        "install",
        ID,
        "--approve-plan",
        digest,
        "--grant-scope",
        "sample",
        "--grant",
        "extensions.plan@1",
        "--grant",
        "observe.attempt@1",
        "--json",
    ];
    let output = common::tokio_cli(root)
        .args(["--no-tui", "--json-errors"])
        .args(install)
        .env(env, &mirror)
        .output()
        .await
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    let error: Value = serde_json::from_str(stderr.lines().last().unwrap()).unwrap();
    assert_eq!(error["error"]["code"], "stale_plan");
    assert_eq!(error["error"]["stage"], "approval");
    assert_eq!(error["error"]["committed"], false);
    let installed = run_cli_json(root, &install, &[(env, &original)]).await;
    assert_eq!(installed["manifest"]["schema_version"], 2);
    // A different market offers the same artifact. Only the original index
    // may restore it, and recovery must keep the negotiated variant.
    let dir = root.join("native-plugins/installed").join(ID);
    fs::rename(&dir, root.join("lost-market")).unwrap();
    let restore = ["plugin", "update", ID, "--json"];
    let denied = run_cli_output(root, &restore, &[(env, &mirror)]).await;
    assert!(!denied.status.success());
    assert!(String::from_utf8_lossy(&denied.stderr).contains("stale_plan"));
    assert!(!dir.exists());
    assert_eq!(
        run_cli_json(root, &restore, &[(env, &original)]).await,
        installed
    );
    let state: Value = serde_json::from_slice(&fs::read(registry).unwrap()).unwrap();
    assert_eq!(legacy_namespace, &state["plugins"][ID]["plan"]["namespace"]);
    let denied = common::tokio_cli(root)
        .args(["--no-tui", "--json-errors", "plugin", "query", ID, "--json"])
        .output()
        .await
        .unwrap();
    assert!(!denied.status.success());
    let stderr = String::from_utf8_lossy(&denied.stderr);
    let error: Value = serde_json::from_str(stderr.lines().last().unwrap()).unwrap();
    assert_eq!(error["error"]["code"], "permission_denied");
    assert_eq!(error["error"]["stage"], "query");

    // A new plugin with no schema-1 equivalent must have a usable market
    // entry without fabricating a legacy artifact or exposing it to old hosts.
    *index.lock().unwrap() = json!({"schema_version":1,"plugins":[],"negotiated_plugins":[{
        "id":ID,"name":"Fixture","version":"1.0.0","description":"Negotiated only",
        "kinds":[],"runtime":"declarative","download_url":format!("http://{addr}/modern.tar.gz"),"sha256":modern_digest
    }]});
    let fresh = tempfile::tempdir().unwrap();
    let plan = run_cli_json(fresh.path(), &args, &[(env, &original)]).await;
    assert_eq!(plan["schema_version"], 2);
    assert_eq!(plan["artifact"]["negotiated"], true);
    assert!(plan["artifact"]["legacy"].is_null());
    let mut approved = install;
    approved[4] = plan["plan_digest"].as_str().unwrap();
    let installed = run_cli_json(fresh.path(), &approved, &[(env, &original)]).await;
    assert_eq!(installed["manifest"]["schema_version"], 2);
}

#[tokio::test]
async fn status_identifies_missing_disabled_packages_without_restoring_them() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let registry = root.join("native-plugins");
    let installed = registry.join("installed");
    for (id, schema) in [("legacy", 1), ("approved", 2)] {
        let source = root.join(format!("private-source-{id}"));
        fs::create_dir(&source).unwrap();
        let manifest = json!({
            "schema_version":schema, "plugin_api":{"major":1,"min_minor":0,"max_minor":0},
            "id":id, "name":"Status fixture", "version":"1.0.0", "description":"Local fixture",
            "kinds":["middleware"], "runtime":{"kind":"declarative"}
        });
        fs::write(source.join("mixin-plugin.json"), manifest.to_string()).unwrap();
        run_cli_json(
            root,
            &["plugin", "install", source.to_str().unwrap(), "--json"],
            &[],
        )
        .await;
        run_cli_json(root, &["plugin", "disable", id, "--json"], &[]).await;
        fs::rename(installed.join(id), root.join(id)).unwrap();
    }
    let state = fs::read(registry.join("state.json")).unwrap();
    let generation = fs::read(registry.join("generation")).unwrap();
    let args = ["plugin", "status", "--json"];
    let status = run_cli_json(root, &args, &[]).await;
    assert_eq!(status["plugins"], json!([]));
    assert_eq!(
        status["missing_disabled_plugins"],
        json!({"approved":"update","legacy":"review_source"})
    );
    assert!(!status.to_string().contains("private-source-"));
    let text = run_cli_output(root, &["plugin", "status"], &[]).await;
    assert!(text.status.success());
    let text = String::from_utf8(text.stdout).unwrap();
    assert!(text.contains("approved [disabled, package missing]"));
    assert!(text.contains("plugin update approved"));
    assert!(text.contains("legacy [disabled, package missing]"));
    assert!(text.contains("plugin plan SOURCE"));
    assert!(!text.contains("plugin update legacy"));
    assert!(!text.contains("Installed plugins: none"));
    assert!(!installed.join("approved").exists());
    assert!(!installed.join("legacy").exists());
    assert_eq!(fs::read(registry.join("state.json")).unwrap(), state);
    assert_eq!(fs::read(registry.join("generation")).unwrap(), generation);

    fs::rename(root.join("approved"), installed.join("approved")).unwrap();
    let mixed = run_cli_json(root, &args, &[]).await;
    assert_eq!(mixed["plugins"][0]["id"], "approved");
    assert_eq!(mixed["plugins"][0]["enabled"], false);
    assert_eq!(
        mixed["missing_disabled_plugins"],
        json!({"legacy":"review_source"})
    );
    // A partial directory is not eligible for missing-directory recovery.
    fs::create_dir(installed.join("legacy")).unwrap();
    let partial = run_cli_json(root, &args, &[]).await;
    assert!(partial.get("missing_disabled_plugins").is_none());
}

#[tokio::test]
async fn node_plan_does_not_start_the_entrypoint() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let marker = root.join("entry-executed");
    let source = root.join("bundle");
    fs::create_dir(&source).unwrap();
    let mut manifest = manifest();
    manifest["runtime"] = json!({"kind": "node_stdio", "entry": "main.mjs"});
    manifest["extensions"][0]["handler"] = json!(true);
    fs::write(source.join("mixin-plugin.json"), manifest.to_string()).unwrap();
    fs::write(
        source.join("main.mjs"),
        format!(
            "import {{writeFileSync}} from 'node:fs'; writeFileSync({}, 'executed');",
            json!(marker.to_str().unwrap())
        ),
    )
    .unwrap();
    let plan = run_cli_json(
        root,
        &["plugin", "plan", source.to_str().unwrap(), "--json"],
        &[],
    )
    .await;
    assert_eq!(plan["executed"], false);
    assert_eq!(plan["scopes"][0]["handler"], true);
    assert!(!marker.exists(), "preview executed the Node entrypoint");
    assert!(!root.join("native-plugins").exists());
}

#[tokio::test]
async fn approved_aggregates_keep_paired_samples_and_private_resets() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let mut usage = manifest();
    usage["id"] = json!("usage-only");
    usage["requires"] = json!([
        "extensions.plan@1",
        "observe.attempt@1",
        "observe.turn@1",
        "metrics.own@1",
        "ui.view@1"
    ]);
    usage["ui"] = json!({"slots":["plugin_detail"]});
    usage["extensions"] = json!([
        {"id":"usage","type":"subscription@1","event":"attempt.finished","fields":["usage.input_tokens","usage.cached_tokens"]},
        {"id":"input","type":"counter@1","from":"usage","sum":"usage.input_tokens"},
        {"id":"hits","type":"counter@1","from":"usage","sum":"usage.cached_tokens"},
        {"id":"share","type":"ratio@1","numerator":"hits","denominator":"input"},
        {"id":"client","type":"subscription@1","event":"turn.finished","fields":["count"]},
        {"id":"turns","type":"counter@1","from":"client","sum":"count"},
        {"id":"detail","type":"view@1","slot":"plugin_detail","cards":[{"label":"Cache","translations":{"zh":"缓存"},"value":"share","percent":true}]}
    ]);
    let mut first = manifest();
    first["id"] = json!("account-a");
    first["permissions"] = json!({"read_body":true,"mutate_body":true});
    first["requires"] = json!([
        "extensions.plan@1",
        "request.policy@1",
        "stream.policy@1",
        "declarative.rules@1",
        "metrics.own@1",
        "operation.bind@1"
    ]);
    first["declarative"] = json!({"redaction_rules":[{"id":"account","kind_tag":"ACCT","label":"Account","enabled":true,"pattern":"acct-[0-9]+","action":"mask_reversible"}]});
    first["ui"] = json!({"actions":[{"id":"begin-again","label":"Reset","dangerous":true}]});
    first["extensions"] = json!([
        {"id":"protect","type":"transform@1","rule":"account"},
        {"id":"masked","type":"counter@1","from":"protect.masked","sum":"count"},
        {"id":"restored","type":"counter@1","from":"protect.restored","sum":"count"},
        {"id":"begin-again","type":"action@1","effect":"metrics.reset","targets":["masked","restored"]}
    ]);
    let mut second = first.clone();
    second["id"] = json!("account-b");
    second["declarative"]["redaction_rules"][0]["pattern"] = json!("other-[0-9]+");
    for m in [usage, first, second] {
        let source = root.join(m["id"].as_str().unwrap());
        fs::create_dir(&source).unwrap();
        fs::write(source.join("mixin-plugin.json"), m.to_string()).unwrap();
        let path = source.to_str().unwrap();
        let plan = run_cli_json(root, &["plugin", "plan", path, "--json"], &[]).await;
        let mut args = vec![
            "plugin",
            "install",
            path,
            "--json",
            "--approve-plan",
            plan["plan_digest"].as_str().unwrap(),
        ];
        for cap in m["requires"].as_array().unwrap() {
            args.extend(["--grant", cap.as_str().unwrap()]);
        }
        for scope in m["extensions"].as_array().unwrap() {
            args.extend(["--grant-scope", scope["id"].as_str().unwrap()]);
        }
        run_cli_json(root, &args, &[]).await;
    }
    let query = ["plugin", "query", "usage-only", "--json"];
    let empty = run_cli_json(root, &query, &[]).await;
    assert_eq!(empty["values"]["share"], Value::Null);
    assert_eq!(empty["read_status"], "no_data");
    let addr=spawn_router(Router::new().route("/v1/responses",post(|Json(body):Json<Value>|async move{
        let request=body["input"].as_str().unwrap();
        assert!(!request.contains("acct-"));
        let token=request.split_whitespace().next().unwrap();
        let usage=match request {
            "second"=>json!({"input_tokens":900,"input_tokens_details":{"cached_tokens":90}}),
            "third"=>json!({"input_tokens":4000}),
            _=>json!({"input_tokens":100,"input_tokens_details":{"cached_tokens":80}})
        };
        let event=json!({"type":"response.completed","response":{"id":"resp_sample","model":"m1","status":"completed","usage":usage,
            "output":[{"type":"function_call","id":"fc_sample","call_id":"call_sample","name":"lookup","arguments":json!({"account":token}).to_string()}]}});
        ([("content-type","text/event-stream")],format!("event: response.completed\ndata: {event}\n\n"))
    }))).await;
    let mut provider = ProviderPreset::Custom.create("sample", "dummy");
    provider.protocol = ProviderProtocol::OpenAiResponses;
    provider.base_url = format!("http://{addr}/v1");
    provider.api_path = "/responses".into();
    provider.model_source = ProviderModelSource::Static;
    provider.selected_models = vec!["m1".into()];
    provider.cached_models = vec![ProviderModel {
        id: "m1".into(),
        ..Default::default()
    }];
    let router = build_test_router_with_config_path(
        gateway_config_from(StoredGatewayConfig {
            providers: vec![provider],
            ..Default::default()
        }),
        &root.join("config.json"),
    );
    for input in ["acct-123 acct-123", "second", "third"] {
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/responses")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({"input":input,"model":"m1-sample","stream":true}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = resp.status();
        let output = String::from_utf8(
            resp.into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        assert_eq!(status, StatusCode::OK, "{output}");
        assert!(
            output.contains(input.split_whitespace().next().unwrap()),
            "{output}"
        );
    }
    for id in ["usage-only", "account-a", "account-b"] {
        let value = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let value = run_cli_json(root, &["plugin", "query", id, "--json"], &[]).await;
                if value["finalized"].as_u64().unwrap() >= if id == "usage-only" { 6 } else { 3 } {
                    break value;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap();
        match id {
            "usage-only" => {
                assert_eq!(value["missing_samples"], 1);
                assert_eq!(
                    value["values"],
                    json!({"input":1000,"hits":170,"turns":3,"share":0.17})
                );
            }
            "account-a" => assert_eq!(value["values"], json!({"masked":2,"restored":1})),
            _ => assert_eq!(value["values"], json!({"masked":0,"restored":0})),
        }
    }
    let action = [
        "plugin",
        "action",
        "--id",
        "account-a",
        "--action",
        "begin-again",
        "--json",
    ];
    reject(root, &action, "--confirm").await;
    run_cli_json(root, &[&action[..], &["--confirm"]].concat(), &[]).await;
    let reset = run_cli_json(root, &["plugin", "query", "account-a", "--json"], &[]).await;
    assert_eq!(reset["values"], json!({"masked":0,"restored":0}));
    let view = run_cli_json(
        root,
        &[
            "plugin",
            "view",
            "usage-only",
            "--locale",
            "zh-CN",
            "--json",
        ],
        &[],
    )
    .await;
    assert_eq!(view["blocks"][0]["cards"][0]["label"], "缓存");
    assert_eq!(view["blocks"][0]["cards"][0]["value"], "17.0%");
    let stale = run_cli_json(
        root,
        &[
            "plugin",
            "query",
            "usage-only",
            "--max-age-secs",
            "0",
            "--json",
        ],
        &[],
    )
    .await;
    assert_eq!(stale["read_status"], "stale");
    assert_eq!(stale["values"]["share"], json!(0.17));
}

#[tokio::test]
async fn interrupted_registry_request_names_the_origin_without_the_package_path() {
    let temp = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            drop(stream);
        }
    });
    let output = run_cli_output(
        temp.path(),
        &["plugin", "plan", "npm:private-fixture@1.0.0"],
        &[("CODEX_MIXIN_PLUGIN_NPM_REGISTRY", &origin)],
    )
    .await;
    task.abort();
    assert!(!output.status.success());
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(error.contains("npm version metadata") && error.contains(&origin));
    assert!(error.contains("proxy") && error.contains("CODEX_MIXIN_PLUGIN_NPM_REGISTRY"));
    assert!(!error.contains("private-fixture"));
    assert!(!temp.path().join("native-plugins/state.json").exists());
}

#[tokio::test]
async fn external_plugin_sources_validate_artifacts_without_executing_install_hooks() {
    use base64::Engine;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    const NPM_ENV: &str = "CODEX_MIXIN_PLUGIN_NPM_REGISTRY";
    const GITHUB_ENV: &str = "CODEX_MIXIN_PLUGIN_GITHUB_ARCHIVE_ORIGIN";
    const COMMIT_ONE: &str = "0123456789012345678901234567890123456789";
    const COMMIT_TWO: &str = "abcdef0123456789abcdef0123456789abcdef01";

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let registry = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", registry.local_addr().unwrap());
    let hit_redirect = Arc::new(AtomicUsize::new(0));
    let artifact = |id, version, prefix: &str| {
        let manifest = json!({
            "schema_version":2,"plugin_api":{"major":1,"min_minor":0,"max_minor":0},
            "id":id,"name":"Native source fixture","description":"Local registry fixture","version":version,
            "kinds":["middleware"],"runtime":{"kind":"declarative"}
        }).to_string();
        let path = format!("{prefix}/mixin-plugin.json");
        let metadata_path = format!("{prefix}/package.json");
        build_tar_gz(&[
            (path.as_str(), manifest.as_bytes()),
            (
                metadata_path.as_str(),
                br#"{"scripts":{"postinstall":"exit 11"}}"#,
            ),
        ])
    };
    let npm_1 = artifact("npm-fixture", "1.0.0", "package");
    let npm_2 = artifact("npm-fixture", "1.1.0", "package");
    let gh_1 = artifact("github-fixture", "1.0.0", "local-GitHub");
    let gh_2 = artifact("github-fixture", "1.1.0", "local-GitHub");
    let mut invalid_gzip = gh_1.clone();
    invalid_gzip.push(1);
    let plain = build_tar_gz(&[("package/package.json", br#"{"name":"some-opencode"}"#)]);
    let nonportable = build_tar_gz(&[("package/NUL.txt", b"file")]);
    let archive = BTreeMap::from([
        ("/npm-old.tgz", npm_1),
        ("/npm-new.tgz", npm_2),
        ("/github-old.tgz", gh_1),
        ("/github-new.tgz", gh_2),
        ("/plain.tgz", plain),
        ("/nonportable.tgz", nonportable),
        ("/invalid-gzip.tgz", invalid_gzip),
    ]);
    let digest = |file: &str| {
        format!(
            "sha512-{}",
            base64::engine::general_purpose::STANDARD
                .encode(ring::digest::digest(&ring::digest::SHA512, &archive[file]).as_ref())
        )
    };
    let old = digest("/npm-old.tgz");
    let new = digest("/npm-new.tgz");
    let plain = digest("/plain.tgz");
    let redirects = Arc::clone(&hit_redirect);
    let fail_next_archive = Arc::new(AtomicBool::new(false));
    let unavailable = Arc::clone(&fail_next_archive);
    let invalid_metadata = Arc::new(AtomicBool::new(false));
    let wrong_type = Arc::clone(&invalid_metadata);
    let origin = base.clone();
    let app = Router::new().fallback(get(move |uri: axum::extract::OriginalUri| {
        let response = match uri.0.path() {
            "/fixture/1.0.0" | "/fixture/latest" if wrong_type.load(Ordering::Relaxed) => {
                Json("private-registry-response").into_response()
            }
            "/npm-new.tgz" if unavailable.swap(false, Ordering::Relaxed) => {
                (StatusCode::SERVICE_UNAVAILABLE, "private-registry-response").into_response()
            }
            "/fixture/1.0.0" => Json(json!({"name":"fixture","version":"1.0.0","dist":{
                "tarball":format!("{origin}/npm-old.tgz"),"integrity":old
            }}))
            .into_response(),
            "/@scope%2Ffixture/1.0.0" => {
                Json(json!({"name":"@scope/fixture","version":"1.0.0","dist":{
                    "tarball":format!("{origin}/npm-old.tgz"),"integrity":old
                }}))
                .into_response()
            }
            "/fixture/1.1.0" | "/fixture/latest" => {
                Json(json!({"name":"fixture","version":"1.1.0","dist":{
                    "tarball":format!("{origin}/npm-new.tgz"),"integrity":new
                }}))
                .into_response()
            }
            "/fixture/1.2.0" => Json(json!({"name":"fixture","version":"1.2.0","dist":{
                "tarball":format!("{origin}/npm-new.tgz"),"integrity":old
            }}))
            .into_response(),
            "/fixture/1.3.0" => Json(json!({"name":"fixture","version":"1.3.0","dist":{
                "tarball":"http://127.0.0.1:9/foreign.tgz","integrity":new
            }}))
            .into_response(),
            "/opencode/1.0.0" => Json(json!({"name":"opencode","version":"1.0.0","dist":{
                "tarball":format!("{origin}/plain.tgz"),"integrity":plain
            }}))
            .into_response(),
            path if path == format!("/demo/repo/tar.gz/{COMMIT_ONE}") => {
                archive["/github-old.tgz"].clone().into_response()
            }
            path if path == format!("/demo/repo/tar.gz/{COMMIT_TWO}") => {
                archive["/github-new.tgz"].clone().into_response()
            }
            path if path.starts_with("/demo/redirect/tar.gz/") => (
                StatusCode::FOUND,
                [(
                    axum::http::header::LOCATION,
                    format!("{origin}/destination"),
                )],
            )
                .into_response(),
            "/destination" => {
                redirects.fetch_add(1, Ordering::Relaxed);
                StatusCode::OK.into_response()
            }
            path if path.starts_with("/demo/unsafe/tar.gz/") => {
                archive["/nonportable.tgz"].clone().into_response()
            }
            path if path.starts_with("/demo/invalid-gzip/tar.gz/") => {
                archive["/invalid-gzip.tgz"].clone().into_response()
            }
            path => archive.get(path).map_or_else(
                || StatusCode::NOT_FOUND.into_response(),
                |bytes| bytes.clone().into_response(),
            ),
        };
        async move { response }
    }));
    let task = tokio::spawn(async move { axum::serve(registry, app).await.unwrap() });
    let env = [(NPM_ENV, base.as_str()), (GITHUB_ENV, base.as_str())];

    let npm = "npm:fixture@1.0.0";
    let before = run_cli_json(root, &["plugin", "plan", npm, "--json"], &env).await;
    let scoped = run_cli_json(
        root,
        &["plugin", "plan", "npm:@scope/fixture@1.0.0", "--json"],
        &env,
    )
    .await;
    assert_eq!(scoped["artifact"]["package"], "@scope/fixture");
    assert_eq!(before["artifact"]["version"], "1.0.0");
    assert_eq!(before["executed"], false);
    assert!(!root.join("native-plugins/state.json").exists());
    let fail = |args: &[&str]| {
        let mut cmd = common::tokio_cli(root);
        cmd.args(["--no-tui", "--json-errors"]).args(args).envs(env);
        async move {
            let output = cmd.output().await.unwrap();
            assert!(!output.status.success());
            String::from_utf8(output.stderr).unwrap()
        }
    };
    assert!(
        fail(&["plugin", "install", npm, "--json"])
            .await
            .contains("--approve-plan")
    );
    assert!(
        fail(&["plugin", "plan", "npm:fixture@latest", "--json"])
            .await
            .contains("exact SemVer")
    );
    let missing = fail(&["plugin", "plan", "npm:fixture@9.0.0", "--json"]).await;
    assert!(missing.contains("npm version metadata") && missing.contains("HTTP 404"));
    assert!(missing.contains(&base) && missing.contains(NPM_ENV));
    assert!(!missing.contains("/fixture/9.0.0"));
    assert!(
        fail(&["plugin", "plan", "npm:fixture@1.2.0", "--json"])
            .await
            .contains("SHA-512 integrity mismatch")
    );
    assert!(
        fail(&["plugin", "plan", "npm:fixture@1.3.0", "--json"])
            .await
            .contains("registry origin")
    );
    assert!(
        fail(&["plugin", "plan", "npm:opencode@1.0.0", "--json"])
            .await
            .contains("valid native Mixin plugin")
    );
    let stale = before["plan_digest"].as_str().unwrap();
    let receipt = run_cli_json(
        root,
        &["plugin", "install", npm, "--approve-plan", stale, "--json"],
        &env,
    )
    .await;
    assert_eq!(receipt["source"], npm);
    // A newer version exists, but a recovery must use the exact original pin.
    let installed = root.join("native-plugins/installed/npm-fixture");
    fs::rename(&installed, root.join("lost-npm")).unwrap();
    let restore = ["--json-errors", "plugin", "update", "npm-fixture", "--json"];
    let denied = run_cli_output(root, &restore, &[(NPM_ENV, "http://127.0.0.1:9")]).await;
    assert!(!denied.status.success());
    let stderr = String::from_utf8_lossy(&denied.stderr);
    let error: Value = serde_json::from_str(stderr.lines().last().unwrap()).unwrap();
    assert_eq!(error["error"]["code"], "stale_plan");
    assert_eq!(error["error"]["committed"], false);
    assert!(!installed.exists());
    assert_eq!(run_cli_json(root, &restore, &env).await, receipt);
    let source = run_cli_json(root, &["plugin", "source", "npm-fixture", "--json"], &env).await;
    assert_eq!(source["details"]["origin_matches_receipt"], true);
    assert_eq!(source["approval"]["plan_digest"], stale);
    // A registry can return HTTP 200 with a private string in place of the metadata object.
    invalid_metadata.store(true, Ordering::Relaxed);
    for [command, target] in [["plan", npm], ["update-check", "npm-fixture"]] {
        let plain = ["plugin", command, target];
        let json = ["--json-errors", "plugin", command, target, "--json"];
        for args in [plain.as_slice(), json.as_slice()] {
            let output = run_cli_output(root, args, &env).await;
            assert!(!output.status.success());
            assert!(output.stdout.is_empty());
            let error = String::from_utf8(output.stderr).unwrap();
            assert!(!error.contains("private-registry-response"));
            assert!(error.contains("plugin installation unchanged"));
            assert!(error.contains("invalid npm version metadata"));
            assert!(error.contains(&base) && error.contains(NPM_ENV));
            if args == json.as_slice() {
                let report: Value = serde_json::from_str(error.lines().last().unwrap()).unwrap();
                assert_eq!(report["error"]["code"], "before_commit");
                assert_eq!(report["error"]["committed"], false);
            }
        }
    }
    invalid_metadata.store(false, Ordering::Relaxed);
    assert_eq!(
        run_cli_json(root, &["plugin", "source", "npm-fixture", "--json"], &env).await,
        source
    );
    let check = run_cli_json(
        root,
        &["plugin", "update-check", "npm-fixture", "--json"],
        &env,
    )
    .await;
    assert_eq!(check["status"], "candidate");
    assert_eq!(check["candidate"]["source"], "npm:fixture@1.1.0");
    assert!(
        fail(&["plugin", "update", "npm-fixture", "--json"])
            .await
            .contains("pinned")
    );
    let next = "npm:fixture@1.1.0";
    let plan = run_cli_json(
        root,
        &[
            "plugin",
            "plan",
            "--update",
            "npm-fixture",
            "--source",
            next,
            "--json",
        ],
        &env,
    )
    .await;
    assert_eq!(plan["plan_digest"], check["candidate"]["plan_digest"]);
    assert!(
        fail(&[
            "plugin",
            "update",
            "npm-fixture",
            "--source",
            next,
            "--approve-plan",
            stale,
            "--json"
        ])
        .await
        .contains("stale_plan")
    );
    let update = [
        "plugin",
        "update",
        "npm-fixture",
        "--source",
        next,
        "--approve-plan",
        plan["plan_digest"].as_str().unwrap(),
        "--json",
    ];
    // A failed download must leave the installed version and the pending approval usable.
    let state = root.join("native-plugins/state.json");
    let original_state = fs::read(&state).unwrap();
    fail_next_archive.store(true, Ordering::Relaxed);
    let failure = fail(&update).await;
    let envelope: Value = serde_json::from_str(failure.lines().last().unwrap()).unwrap();
    assert_eq!(envelope["error"]["code"], "before_commit");
    assert_eq!(envelope["error"]["committed"], false);
    let message = envelope["error"]["message"].as_str().unwrap();
    assert!(message.contains("plugin installation unchanged"));
    assert!(message.contains("npm archive") && message.contains("HTTP 503"));
    assert!(message.contains(&base) && message.contains(NPM_ENV));
    assert!(!failure.contains("/npm-new.tgz") && !failure.contains("private-registry-response"));
    assert_eq!(fs::read(&state).unwrap(), original_state);
    assert_eq!(
        run_cli_json(root, &["plugin", "source", "npm-fixture", "--json"], &env).await,
        source
    );
    let updated = run_cli_json(root, &update, &env).await;
    assert_eq!(updated["source"], next);

    let github = format!("github:demo/repo@{COMMIT_ONE}");
    let pinned = run_cli_json(root, &["plugin", "plan", &github, "--json"], &env).await;
    assert_eq!(pinned["artifact"]["commit"], COMMIT_ONE);
    run_cli_json(
        root,
        &[
            "plugin",
            "install",
            &github,
            "--approve-plan",
            pinned["plan_digest"].as_str().unwrap(),
            "--json",
        ],
        &env,
    )
    .await;
    let check = run_cli_json(
        root,
        &["plugin", "update-check", "github-fixture", "--json"],
        &env,
    )
    .await;
    assert_eq!(check["status"], "pinned");
    let next = format!("github:demo/repo@{COMMIT_TWO}");
    let check = run_cli_json(
        root,
        &[
            "plugin",
            "update-check",
            "github-fixture",
            "--source",
            &next,
            "--json",
        ],
        &env,
    )
    .await;
    assert_eq!(check["candidate"]["artifact"]["commit"], COMMIT_TWO);
    assert!(
        fail(&["plugin", "plan", "github:demo/repo@main", "--json"])
            .await
            .contains("full 40-digit commit")
    );
    let redirect = format!("github:demo/redirect@{COMMIT_ONE}");
    let rejection = fail(&["plugin", "plan", &redirect, "--json"]).await;
    assert!(rejection.contains("redirects are disabled"));
    assert!(rejection.contains("GitHub archive") && rejection.contains(GITHUB_ENV));
    assert!(rejection.contains(&base) && !rejection.contains("/destination"));
    assert_eq!(hit_redirect.load(Ordering::Relaxed), 0);
    let unsafe_path = format!("github:demo/unsafe@{COMMIT_ONE}");
    assert!(
        fail(&["plugin", "plan", &unsafe_path, "--json"])
            .await
            .contains("nonportable path")
    );
    let invalid_gzip = format!("github:demo/invalid-gzip@{COMMIT_ONE}");
    assert!(
        fail(&["plugin", "plan", &invalid_gzip, "--json"])
            .await
            .contains("unexpected data after plugin gzip stream")
    );
    task.abort();
}

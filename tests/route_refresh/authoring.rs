//! Exercise the route-set command used by the Docker web panel, against an
//! isolated encrypted config and a real provider catalog discovery.

use super::{provider_models, run_cli, spawn_models_upstream};
use codex_mixin::config::{
    StoredGatewayConfig, load_stored_config_from_path, save_stored_config_to_path,
};
use codex_mixin::provider::ProviderPreset;
use serde_json::json;
use std::path::PathBuf;
use std::process::Output;
use std::sync::{Arc, Mutex};

const A: &str = "source-openrouter";
const B: &str = "backup-openrouter";
const C: &str = "other-openrouter";
const BAD: &str = "typo-openrouter";

struct Editor {
    directory: tempfile::TempDir,
    config: PathBuf,
}

impl Editor {
    async fn new() -> Self {
        let registry = Arc::new(Mutex::new(vec!["backup".to_owned(), "other".to_owned()]));
        let address = spawn_models_upstream(registry).await;
        let directory = tempfile::tempdir().unwrap();
        let config = directory.path().join("config.json");
        let mut provider = ProviderPreset::OpenRouter.create("openrouter", "fixture-key");
        provider.base_url = format!("http://{address}");
        provider.models_refreshed_at_ms = Some(1);
        provider.cached_models = provider_models(&["source", "backup", "other"]);
        provider.selected_models = ["source", "backup", "other"].map(str::to_owned).to_vec();
        save_stored_config_to_path(
            &config,
            &StoredGatewayConfig {
                providers: vec![provider],
                ..StoredGatewayConfig::default()
            },
        )
        .unwrap();
        Self { directory, config }
    }

    async fn run(&self, args: &[&str]) -> Output {
        run_cli(self.directory.path(), &self.config, args).await
    }

    async fn set(
        &self,
        id: Option<&str>,
        source: &str,
        backups: &[&str],
        replace: Option<&str>,
    ) -> Output {
        let route =
            json!({"kind":"failover", "id":id, "source":source, "fallbacks":backups}).to_string();
        let mut args = vec!["--no-tui", "route", "set", "--route-json", route.as_str()];
        if let Some(previous) = replace {
            args.extend(["--replace-model", previous]);
        }
        self.run(&args).await
    }

    async fn reject(
        &self,
        id: Option<&str>,
        source: &str,
        backups: &[&str],
        replace: Option<&str>,
        bad: &str,
    ) {
        let before = std::fs::read(&self.config).unwrap();
        let out = self.set(id, source, backups, replace).await;
        assert!(
            !out.status.success(),
            "saved a newly selected unavailable model: {bad}"
        );
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(error.contains(bad), "expected {bad} in: {error}");
        assert_eq!(
            std::fs::read(&self.config).unwrap(),
            before,
            "failed route set changed the config"
        );
    }

    async fn delist_a(&self) {
        success(
            self.run(&["--no-tui", "providers", "discover", "openrouter"])
                .await,
        );
    }

    fn stored(&self) -> StoredGatewayConfig {
        load_stored_config_from_path(&self.config).unwrap().unwrap()
    }
}

fn success(out: Output) {
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn new_failovers_reject_unknown_members_without_writing() {
    let editor = Editor::new().await;
    editor.reject(Some("named"), BAD, &[B], None, BAD).await;
    editor
        .reject(None, A, &[B, BAD], Some("auto/absent"), BAD)
        .await;
    assert!(editor.stored().failover_routes.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn edits_preserve_delisted_members_but_check_new_or_promoted_references() {
    let editor = Editor::new().await;
    success(editor.set(Some("old"), A, &[B], None).await);
    editor.delist_a().await;
    // Implicit edit and unrelated new route both write the whole config.
    success(editor.set(Some("old"), A, &[B, C], None).await);
    success(editor.set(Some("unrelated"), B, &[C], None).await);
    editor.reject(Some("unrelated"), A, &[C], None, A).await;
    editor.reject(Some("old"), A, &[B, BAD], None, BAD).await;
    // Explicit rename: promote a live backup and retain the old source as a backup.
    success(
        editor
            .set(Some("renamed"), B, &[A, C], Some("auto/old"))
            .await,
    );
    editor.reject(Some("renamed"), A, &[B, C], None, A).await;
    success(editor.set(Some("renamed"), B, &[C, A], None).await);
    let stored = editor.stored();
    assert!(stored.disabled_routes.is_empty());
    assert_eq!(stored.failover_routes.len(), 2);
    assert_eq!(stored.failover_routes[0].entry_model(), "auto/renamed");
    assert_eq!(stored.failover_routes[0].source, B);
    assert_eq!(stored.failover_routes[0].fallbacks, [C, A]);
}

#[tokio::test(flavor = "multi_thread")]
async fn disabled_edits_validate_against_the_exact_anonymous_route_being_replaced() {
    let editor = Editor::new().await;
    success(editor.set(None, A, &[B], None).await);
    success(
        editor
            .run(&["--no-tui", "route", "disable", "--model", A])
            .await,
    );
    editor.delist_a().await;
    // Anonymous upsert falls back to its matching source when the supplied
    // replacement entry does not exist. The same rule must govern validation.
    success(editor.set(None, A, &[C], Some("auto/absent")).await);
    editor.reject(None, A, &[C, BAD], None, BAD).await;
    // A second named route is new, even though its source matches this route.
    editor
        .reject(Some("separate"), A, &[C], Some("auto/absent"), A)
        .await;
    let stored = editor.stored();
    assert_eq!(stored.disabled_routes, [A]);
    assert_eq!(stored.failover_routes.len(), 1);
    assert_eq!(stored.failover_routes[0].fallbacks, [C]);
}

#[tokio::test(flavor = "multi_thread")]
async fn explicit_replacement_cannot_overwrite_a_different_existing_route() {
    let editor = Editor::new().await;
    success(editor.set(None, A, &[B], None).await);
    let fusion = json!({
        "kind":"fusion", "id":"separate", "critic_models":[B], "judge_model":B, "final_model":C
    })
    .to_string();
    success(
        editor
            .run(&["--no-tui", "route", "set", "--route-json", &fusion])
            .await,
    );
    editor.delist_a().await;
    let before = std::fs::read(&editor.config).unwrap();
    let failover = json!({"kind":"failover", "source":A, "fallbacks":[C]}).to_string();

    for (replace, definition) in [("auto/separate", &failover), (A, &fusion)] {
        let out = editor
            .run(&[
                "--no-tui",
                "route",
                "set",
                "--replace-model",
                replace,
                "--route-json",
                definition,
            ])
            .await;
        assert!(
            !out.status.success(),
            "merged two separately configured routes"
        );
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(
            error.contains(A) && error.contains("auto/separate"),
            "{error}"
        );
        assert_eq!(std::fs::read(&editor.config).unwrap(), before);
    }
    let unchanged = editor.stored();
    assert_eq!(unchanged.fusion_profiles[0].model_slug(), "auto/separate");
    assert_eq!(unchanged.failover_routes[0].fallbacks, [B]);

    // Changing kind is still allowed when the destination entry is free.
    success(
        editor
            .set(Some("new"), B, &[C], Some("auto/separate"))
            .await,
    );
    let updated = editor.stored();
    assert!(updated.fusion_profiles.is_empty());
    assert_eq!(updated.failover_routes.len(), 2);
    assert_eq!(updated.failover_routes[0].fallbacks, [B]);
}

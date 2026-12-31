use super::*;

const MODEL: &str = "test-model-fixture";
const MAX_DEVICES: u16 = 2;
const VALID_MINUTES: i64 = 7;

struct InvitationHost {
    _gateway: common::Gateway,
    directory: tempfile::TempDir,
    root: String,
    client: reqwest::Client,
}

impl InvitationHost {
    async fn start() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let (upstream, _) = spawn_quota_warmup_upstream().await;
        let mut provider = ProviderPreset::Custom.create("fixture", "upstream-key");
        provider.base_url = upstream;
        provider.model_source = ProviderModelSource::Static;
        provider.model_selection = ModelSelectionMode::All;
        provider.cached_models.push(ProviderModel {
            id: "test-model".into(),
            ..Default::default()
        });
        save_stored_config_to_path(
            &directory.path().join("config.json"),
            &StoredGatewayConfig {
                providers: vec![provider],
                ..Default::default()
            },
        )
        .unwrap();
        let mut gateway = common::Gateway(
            common::tokio_cli(directory.path())
                .args(["--no-tui", "start", "--bind", "127.0.0.1:0"])
                .stdout(Stdio::null())
                .stderr(Stdio::inherit())
                .kill_on_drop(true)
                .spawn()
                .unwrap(),
        );
        let runtime =
            wait_for_runtime(&directory.path().join("runtime.json"), &mut gateway.0).await;
        Self {
            _gateway: gateway,
            directory,
            root: format!("http://{}", runtime.bind),
            client: reqwest::Client::builder()
                .no_proxy()
                .timeout(STARTUP_TIMEOUT)
                .build()
                .unwrap(),
        }
    }

    async fn remote_json(&self, args: &[&str]) -> Value {
        let output = common::tokio_cli(self.directory.path())
            .args(["--no-tui", "remote"])
            .args(args)
            .arg("--json")
            .output()
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }

    async fn invite(&self) -> Value {
        let limits = json!({"budgets":[{
            "source":"custom", "unit":"requests", "period":"month", "percent":100, "total":1
        }]});
        self.remote_json(&[
            "invite",
            "--url",
            &self.root,
            "--name",
            "laptop",
            "--limits-json",
            &limits.to_string(),
            "--expires-in-minutes",
            &VALID_MINUTES.to_string(),
            "--max-devices",
            &MAX_DEVICES.to_string(),
        ])
        .await
    }

    async fn pair(&self, invitation: &Value) -> reqwest::Response {
        let (_, ticket) = invitation["link"]
            .as_str()
            .unwrap()
            .split_once('#')
            .unwrap();
        self.client
            .post(format!("{}/mixin/v1/pair", self.root))
            .bearer_auth(ticket)
            .send()
            .await
            .unwrap()
    }

    fn with_grant(&self, grant: &Value, path: &str) -> reqwest::RequestBuilder {
        self.client
            .get(format!("{}/mixin/v1/{path}", self.root))
            .bearer_auth(grant["key"].as_str().unwrap())
    }

    async fn respond(&self, grant: &Value) -> reqwest::Response {
        self.client
            .post(format!("{}/mixin/v1/responses", self.root))
            .bearer_auth(grant["key"].as_str().unwrap())
            .json(&json!({"model": MODEL, "input": "hello", "stream": true}))
            .send()
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn remote_invitation_caps_concurrent_pairing_and_isolates_grants() {
    let host = InvitationHost::start().await;
    let invite = host.invite().await;
    let invite_id = invite["id"].as_str().unwrap();
    assert_eq!(invite["max_devices"], MAX_DEVICES);
    assert_eq!(invite["paired_devices"], 0);
    assert_eq!(invite["remaining_devices"], MAX_DEVICES);
    let listed = host.remote_json(&["devices"]).await;
    let pending = &listed["devices"][0];
    assert_eq!(pending["id"], invite_id);
    assert_eq!(pending["status"], "pending");
    assert_eq!(pending["expires_at"], invite["expires_at"]);
    assert_eq!(pending["max_devices"], MAX_DEVICES);
    assert_eq!(pending["paired_devices"], 0);
    assert_eq!(pending["remaining_devices"], MAX_DEVICES);
    assert_eq!(
        pending["expires_at"].as_i64().unwrap() - pending["created_at"].as_i64().unwrap(),
        VALID_MINUTES * 60
    );

    let first: Value = host
        .pair(&invite)
        .await
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let listed = host.remote_json(&["devices"]).await;
    let pending = listed["devices"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == invite_id)
        .unwrap();
    assert_eq!(pending["paired_devices"], 1);
    assert_eq!(pending["remaining_devices"], 1);

    // Race three requests for the last slot; only one can create a grant.
    let (a, b, c) = tokio::join!(host.pair(&invite), host.pair(&invite), host.pair(&invite));
    let mut successes = Vec::new();
    for response in [a, b, c] {
        match response.status() {
            StatusCode::OK => successes.push(response.json::<Value>().await.unwrap()),
            status => assert_eq!(status, StatusCode::UNAUTHORIZED),
        }
    }
    assert_eq!(successes.len(), 1);
    let second = &successes[0];
    assert!(first["device_id"] != second["device_id"]);
    assert!(first["key"] != second["key"]);
    let listed = host.remote_json(&["devices"]).await;
    let devices = listed["devices"].as_array().unwrap();
    assert_eq!(devices.len(), usize::from(MAX_DEVICES));
    for grant in [&first, second] {
        assert_ne!(grant["device_id"], invite_id);
        assert!(
            devices
                .iter()
                .any(|row| row["id"] == grant["device_id"] && row["status"] == "paired")
        );
    }

    for grant in [&first, second] {
        let events = host
            .respond(grant)
            .await
            .error_for_status()
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(events.contains("response.completed"));
        assert_eq!(
            host.respond(grant).await.status(),
            StatusCode::TOO_MANY_REQUESTS
        );
    }
    let first_id = first["device_id"].as_str().unwrap();
    assert_eq!(
        host.remote_json(&["revoke", first_id]).await["revoked"],
        first_id
    );
    assert_eq!(
        host.with_grant(&first, "models")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        host.with_grant(second, "models")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert_eq!(host.pair(&invite).await.status(), StatusCode::UNAUTHORIZED);
    // Even when the last slot is gone, the link ID revokes remaining devices.
    assert_eq!(
        host.remote_json(&["revoke", invite_id]).await["revoked"],
        invite_id
    );
    assert_eq!(
        host.with_grant(second, "models")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn remote_invitation_expiry_preserves_devices_until_link_revocation() {
    let host = InvitationHost::start().await;
    for expire in [true, false] {
        let invite = host.invite().await;
        let invite_id = invite["id"].as_str().unwrap();
        let grant: Value = host
            .pair(&invite)
            .await
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        if expire {
            // Backdate only the invitation to exercise the real clock check without a long wait.
            let ledger = host.directory.path().join("config.json.devices.json");
            let mut rows: Vec<Value> = serde_json::from_slice(&fs::read(&ledger).unwrap()).unwrap();
            let pending = rows.iter_mut().find(|row| row["id"] == invite_id).unwrap();
            pending["expires_at"] = json!(chrono::Utc::now().timestamp() - 1);
            let file = tempfile::NamedTempFile::new_in(host.directory.path()).unwrap();
            serde_json::to_writer(file.as_file(), &rows).unwrap();
            file.persist(&ledger).unwrap();
            assert_eq!(host.pair(&invite).await.status(), StatusCode::UNAUTHORIZED);
        }
        assert_eq!(
            host.with_grant(&grant, "models")
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
        let listed = host.remote_json(&["devices"]).await;
        let devices = listed["devices"].as_array().unwrap();
        let device = devices
            .iter()
            .find(|row| row["id"] == grant["device_id"])
            .unwrap();
        assert_eq!(device["invitation_id"], invite_id);
        assert_eq!(devices.iter().any(|row| row["id"] == invite_id), !expire);
        assert_eq!(
            host.remote_json(&["revoke", invite_id]).await["revoked"],
            invite_id
        );
        assert_eq!(host.pair(&invite).await.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            host.with_grant(&grant, "models")
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(host.remote_json(&["devices"]).await["devices"], json!([]));
    }
}

#[tokio::test]
async fn remote_invitation_revokes_every_pairing_including_during_confirmation() {
    let host = InvitationHost::start().await;
    let separate = host.invite().await;
    let survivor: Value = host
        .pair(&separate)
        .await
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    for count in [1, 2, 3] {
        let link = host
            .remote_json(&[
                "invite",
                "--url",
                &host.root,
                "--name",
                "laptop",
                "--max-devices",
                &count.to_string(),
            ])
            .await;
        let mut paired = Vec::new();
        if count > 1 {
            paired.push(
                host.pair(&link)
                    .await
                    .error_for_status()
                    .unwrap()
                    .json::<Value>()
                    .await
                    .unwrap(),
            );
        }
        // The confirmation holds the pending ID, even if the next pairing
        // consumes the last slot and removes the pending row.
        let snapshot = host.remote_json(&["devices"]).await;
        let pending = snapshot["devices"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == link["id"] && row["status"] == "pending")
            .unwrap();
        let id = pending["id"].as_str().unwrap();
        paired.push(
            host.pair(&link)
                .await
                .error_for_status()
                .unwrap()
                .json()
                .await
                .unwrap(),
        );
        let history = |device: &Value| {
            host.directory
                .path()
                .join("config.json.history")
                .join(format!("{}.sqlite3", device["device_id"].as_str().unwrap()))
        };
        for device in &paired {
            let text = host
                .respond(device)
                .await
                .error_for_status()
                .unwrap()
                .text()
                .await
                .unwrap();
            assert!(text.contains("response.completed"));
            assert!(history(device).exists());
        }
        assert_eq!(host.remote_json(&["revoke", id]).await["revoked"], id);
        assert_eq!(host.pair(&link).await.status(), StatusCode::UNAUTHORIZED);
        for device in &paired {
            assert_eq!(
                host.with_grant(device, "models")
                    .send()
                    .await
                    .unwrap()
                    .status(),
                StatusCode::UNAUTHORIZED
            );
            assert!(!history(device).exists());
        }
        assert_eq!(
            host.with_grant(&survivor, "models")
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
    }
}

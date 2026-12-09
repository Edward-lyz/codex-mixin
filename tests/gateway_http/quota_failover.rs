use super::*;

const PRIMARY: &str = "DeepSeek-V4-Flash";
const BACKUP: &str = "panel-a";
const MODEL: &str = "DeepSeek-V4-Flash-custom";

fn sse(data: &str) -> Response {
    (
        [(header::CONTENT_TYPE, "text/event-stream")],
        data.to_owned(),
    )
        .into_response()
}

fn answered() -> Response {
    sse(
        "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"id\":\"local\",\"output\":[]}}\n\n",
    )
}

fn exhausted() -> Response {
    (
        StatusCode::TOO_MANY_REQUESTS,
        Json(json!({"error":{"code":"insufficient_quota","message":"not schedulable"}})),
    )
        .into_response()
}

async fn fixture<F, Fut>(reply: F, protocol: ProviderProtocol) -> (String, Arc<Mutex<Vec<String>>>)
where
    F: Fn(String, usize) -> Fut + Clone + Send + Sync + 'static,
    Fut: std::future::Future<Output = Response> + Send,
{
    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let recorded = Arc::clone(&calls);
    let upstream = Router::new().route(
        "/v1/test",
        post(move |Json(body): Json<Value>| {
            let model = body["model"].as_str().unwrap().to_owned();
            let n = {
                let mut calls = recorded.lock().unwrap();
                calls.push(model.clone());
                calls.iter().filter(|m| *m == &model).count()
            };
            reply(model, n)
        }),
    );
    let mut config = test_config(spawn_router(upstream).await);
    config.providers[0].protocol = protocol;
    config.providers[0].api_path = "/v1/test".to_owned();
    for (primary, backup) in [
        (MODEL, "panel-a-custom"),
        ("panel-b-custom", "judge-custom"),
    ] {
        config.failover_routes.push(FailoverRoute {
            source: primary.to_owned(),
            fallbacks: vec![backup.to_owned()],
            ..Default::default()
        });
    }
    (spawn_gateway_with_config(config).await, calls)
}

async fn request(gateway: &str, model: &str) -> String {
    let mut request = responses_request();
    request["model"] = json!(model);
    reqwest::Client::new()
        .post(format!("{gateway}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&request)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap()
}

#[tokio::test]
async fn quota_holds_only_the_exhausted_route_after_a_successful_fallback() {
    let (gateway, calls) = fixture(
        |model, _| async move {
            if model == PRIMARY {
                exhausted()
            } else {
                answered()
            }
        },
        ProviderProtocol::OpenAiResponses,
    )
    .await;
    for model in [MODEL, MODEL, "panel-b-custom"] {
        assert!(
            request(&gateway, model)
                .await
                .contains("response.completed")
        );
    }
    assert_eq!(*calls.lock().unwrap(), [PRIMARY, BACKUP, BACKUP, "panel-b"]);
}

#[tokio::test]
async fn quota_does_not_hold_on_rate_limit_or_unconfirmed_backup() {
    let (gateway, calls) = fixture(|model, n| async move {
        match (model.as_str(), n) {
            (PRIMARY, 1) => (StatusCode::TOO_MANY_REQUESTS, [(header::RETRY_AFTER,"60")],
                Json(json!({"error":{"code":"rate_limit_exceeded","message":"requests per minute"}}))).into_response(),
            (PRIMARY, _) => exhausted(),
            (_, 2) => sse("event: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"error\":{\"message\":\"backup failed\"}}}\n\n"),
            (_, 3) => sse("event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"metadata-only\"}}\n\n"),
            _ => answered(),
        }
    }, ProviderProtocol::OpenAiResponses).await;
    for _ in 0..5 {
        request(&gateway, MODEL).await;
    }
    assert_eq!(
        *calls.lock().unwrap(),
        [
            PRIMARY, BACKUP, PRIMARY, BACKUP, PRIMARY, BACKUP, PRIMARY, BACKUP, BACKUP
        ]
    );
}

#[tokio::test]
async fn quota_uses_structured_pre_output_stream_errors_across_message_conversion() {
    let (gateway, calls) = fixture(|model, n| async move {
        if model == PRIMARY {
            sse("event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"insufficient_quota\",\"message\":\"contact billing\"}}\n\n")
        } else if n == 1 {
            sse("event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"meta\"}}\n\n")
        } else {
            sse(&text_sse())
        }
    }, ProviderProtocol::AnthropicMessages).await;
    assert!(request(&gateway, MODEL).await.contains("response.failed"));
    for _ in 0..2 {
        assert!(
            request(&gateway, MODEL)
                .await
                .contains("response.completed")
        );
    }
    assert_eq!(
        *calls.lock().unwrap(),
        [PRIMARY, BACKUP, PRIMARY, BACKUP, BACKUP]
    );
}

#[tokio::test]
async fn quota_late_backup_cannot_reinstall_a_hold_after_primary_recovery() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let (signal, gate) = (Arc::clone(&entered), Arc::clone(&release));
    let (gateway, calls) = fixture(move |model, n| {
        let (signal, gate) = (Arc::clone(&signal), Arc::clone(&gate));
        async move {
            if model == PRIMARY && n == 1 {
                return (StatusCode::TOO_MANY_REQUESTS, "Monthly quota exhausted.").into_response();
            }
            if model == BACKUP && n == 1 {
                let body = async_stream::stream! {
                    signal.notify_one();
                    gate.notified().await;
                    yield Ok::<_, std::convert::Infallible>("event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\n");
                };
                return ([(header::CONTENT_TYPE,"text/event-stream")], Body::from_stream(body)).into_response();
            }
            answered()
        }
    }, ProviderProtocol::OpenAiResponses).await;
    let url = gateway.clone();
    let first = tokio::spawn(async move { request(&url, MODEL).await });
    tokio::time::timeout(Duration::from_secs(8), entered.notified())
        .await
        .unwrap();
    assert!(
        request(&gateway, MODEL)
            .await
            .contains("response.completed")
    );
    release.notify_one();
    assert!(first.await.unwrap().contains("response.output_text.delta"));
    assert!(
        request(&gateway, MODEL)
            .await
            .contains("response.completed")
    );
    assert_eq!(*calls.lock().unwrap(), [PRIMARY, BACKUP, PRIMARY, PRIMARY]);
}

#[tokio::test]
async fn quota_retries_once_at_reset_and_restores_primary_priority() {
    let probing = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let (entered, unblock) = (Arc::clone(&probing), Arc::clone(&release));
    let (gateway, calls) = fixture(
        move |model, n| {
            let (entered, unblock) = (Arc::clone(&entered), Arc::clone(&unblock));
            async move {
                if model == PRIMARY && n == 1 {
                    return (
                        StatusCode::TOO_MANY_REQUESTS,
                        [(header::RETRY_AFTER, "1")],
                        Json(json!({"error":{"type":"insufficient_quota"}})),
                    )
                        .into_response();
                }
                if model == PRIMARY && n == 2 {
                    entered.notify_one();
                    unblock.notified().await;
                }
                answered()
            }
        },
        ProviderProtocol::OpenAiResponses,
    )
    .await;
    assert!(
        request(&gateway, MODEL)
            .await
            .contains("response.completed")
    );
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let url = gateway.clone();
    let probe = tokio::spawn(async move { request(&url, MODEL).await });
    tokio::time::timeout(Duration::from_secs(8), probing.notified())
        .await
        .unwrap();
    let peers = tokio::time::timeout(
        Duration::from_secs(8),
        join_all((0..4).map(|_| request(&gateway, MODEL))),
    )
    .await
    .unwrap();
    release.notify_one();
    assert!(probe.await.unwrap().contains("response.completed"));
    assert!(peers.iter().all(|body| body.contains("response.completed")));
    assert!(
        request(&gateway, MODEL)
            .await
            .contains("response.completed")
    );
    assert_eq!(
        *calls.lock().unwrap(),
        [
            PRIMARY, BACKUP, PRIMARY, BACKUP, BACKUP, BACKUP, BACKUP, PRIMARY
        ]
    );
}

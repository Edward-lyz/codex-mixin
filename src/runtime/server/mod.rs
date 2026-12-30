use std::convert::Infallible;

use axum::body::Body;
use axum::extract::ws::{Message as AxumWsMessage, WebSocket, WebSocketUpgrade};
use axum::extract::{OriginalUri, Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use bytes::Bytes;
use futures_util::stream::{BoxStream, SplitSink};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tower_http::compression::CompressionLayer;
use tower_http::decompression::RequestDecompressionLayer;

use crate::benchmark::{BenchmarkSnapshotResponse, ModelBenchmarkManager, StartBenchmarkRequest};
use crate::config::GatewayConfig;
use crate::config::validate_fusion_profiles;
use crate::error::GatewayError;
use crate::fusion::{FusionEngine, should_fuse_turn};
use crate::gateway::{
    CacheShapeTracker, ClientProtocol, ProviderTokenUsage, RequestPlan, ResolvedModelRoute,
};
use crate::images::ImageRouteRegistry;
use crate::protocol::ResponseStream;
use crate::protocol::sse::encode_event;
use crate::provider::{ProviderRegistry, ProviderRuntime};
use crate::web_search::{WebSearchCapabilities, WebSearchProbeSummary};

mod activity;
pub(crate) mod auth;
mod chat_http;
mod claude_desktop;
mod compact;
mod continuation;
mod cors;
mod error_response;
mod gemini;
mod images;
mod messages_count;
mod messages_http;
mod plugin_mcp;
mod realtime;
pub mod relay;
mod remote;
mod request_body;
mod responses_http;
mod responses_ws;
mod routes;
mod state;

pub use remote::{QuotaReader, RemoteApi};
pub use routes::{
    LiveGateway, ServeExit, router, serve, serve_on_listener, serve_with_reloads, serve_with_remote,
};
pub use state::{AnthropicByteStream, AppState};

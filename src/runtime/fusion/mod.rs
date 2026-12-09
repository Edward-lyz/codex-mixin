use std::convert::Infallible;
use std::path::PathBuf;
use std::time::Duration;

use axum::http::HeaderMap;
use bytes::Bytes;
use futures_util::stream::FuturesUnordered;
use futures_util::{StreamExt, TryFutureExt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::config::{FusionMode, FusionProfile};
use crate::error::GatewayError;
use crate::gateway::{GatewayExecutor, RequestPlan, UpstreamRouting, collect_response_stream};
use crate::protocol::ResponseStream;
use crate::protocol::sse::{SseDecoder, encode_event, encode_raw_event};

use self::tools::PanelToolExecutor;

mod analysis;
mod cli_runner;
mod engine;
mod health;
mod policy;
mod prompts;
mod render;
mod routing;
mod scorer;
mod session;
mod tools;
mod types;

pub use engine::FusionEngine;
pub use routing::should_fuse_turn;
pub use session::{FusionMetricsSnapshot, FusionRuntime};

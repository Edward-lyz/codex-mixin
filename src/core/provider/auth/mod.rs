//! Provider credential handling.
//!
//! Everything that mints, captures, or signs upstream credentials lives
//! here: AWS SigV4 request signing, the Baidu DUCX native-auth runtime with
//! its capture proxy, agy OAuth token management, and environment-sourced custom headers.

pub(crate) mod agy;
pub(crate) mod aws_sigv4;
pub(crate) mod capture;
pub(crate) mod chatgpt_api;
pub(crate) mod claude_code;
pub(crate) mod copilot;
pub(crate) mod ducx;
pub(crate) mod external;
pub(crate) mod gemini_cli;
pub(crate) mod kiro;

pub(crate) mod oauth;
pub(crate) mod official;

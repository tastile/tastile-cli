//! Unauthenticated operational endpoints (`GET /v1/health`, `GET /v1/ready`).
//!
//! These endpoints carry no credential and report deployment state —
//! including migration status — that `tastile doctor` surfaces for the
//! Muse P8 / core#301 "ready vs minimum migration" distinction.

use serde::Deserialize;

use crate::client::ApiClient;
use crate::error::ApiResult;

/// Compile-time build metadata echoed by Core diagnostics.
#[derive(Debug, Clone, Deserialize)]
pub struct BuildIdentity {
    #[serde(default)]
    pub commit_sha: Option<String>,
    #[serde(default)]
    pub dirty: Option<bool>,
    #[serde(default)]
    pub build_mode: Option<String>,
    #[serde(default)]
    pub build_timestamp: Option<String>,
}

/// `GET /v1/health` response (`handlers::auth::HealthView`).
#[derive(Debug, Clone, Deserialize)]
pub struct HealthView {
    pub status: String,
    pub database: String,
    pub bridge_secret: String,
    pub version: String,
    #[serde(default)]
    pub build_identity: Option<BuildIdentity>,
}

/// `GET /v1/ready` response (`handlers::auth::ReadyView`). Core returns
/// this body with HTTP 503 when the required migration is missing, so the
/// probe keeps the payload alongside the status code.
#[derive(Debug, Clone, Deserialize)]
pub struct ReadyView {
    pub status: String,
    pub database: String,
    pub migration: String,
    pub minimum_migration: String,
    #[serde(default)]
    pub applied_migration_latest: Option<String>,
    #[serde(default)]
    pub applied_migration_count: Option<i64>,
    #[serde(default)]
    pub build_identity: Option<BuildIdentity>,
}

/// Result of a `/v1/ready` probe: HTTP status plus the decoded view when
/// the body matched the expected shape.
#[derive(Debug)]
pub struct ReadyProbe {
    pub http_status: u16,
    pub view: Option<ReadyView>,
}

/// `GET /v1/ready` — tolerates the 503 `not_ready` response body.
pub async fn get_ready(client: &ApiClient) -> ApiResult<ReadyProbe> {
    let (status, body) = client.get_json_unauthenticated("/v1/ready").await?;
    let view = serde_json::from_value(body).ok();
    Ok(ReadyProbe {
        http_status: status,
        view,
    })
}

/// `GET /v1/health` — 200-only in practice; a non-JSON body decodes to
/// `None` rather than failing the diagnostic.
pub async fn get_health(client: &ApiClient) -> ApiResult<(u16, Option<HealthView>)> {
    let (status, body) = client.get_json_unauthenticated("/v1/health").await?;
    Ok((status, serde_json::from_value(body).ok()))
}

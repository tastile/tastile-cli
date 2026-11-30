//! `tastile doctor` — environment diagnostics. Deliberately hides secrets.

use std::process::ExitCode;

use crate::app::AppContext;
use anyhow::Result;
use tastile_api::{ApiClient, ApiConfig};

pub async fn run(cfg: tastile_config::Config) -> Result<ExitCode> {
    let ctx = AppContext::load(cfg)?;

    crate::outln!("tastile doctor");
    crate::outln!("--------------");
    crate::outln!();

    crate::outln!("Versions:");
    crate::outln!("  tastile-cli:    {}", env!("CARGO_PKG_VERSION"));
    crate::outln!(
        "  pinned openapi: {} ({})",
        tastile_api::API_VERSION,
        tastile_api::API_TITLE
    );
    crate::outln!("  rustc:          {}", rustc_version_runtime());
    crate::outln!();

    crate::outln!("Configuration:");
    crate::outln!("  api_url:   {}", ctx.config.api_url);
    crate::outln!("  web_url:   {}", ctx.config.web_url);
    crate::outln!("  timeout:   {} ms", ctx.config.api_timeout_ms);
    crate::outln!("  config:    {:?}", tastile_config::default_config_path());
    crate::outln!();

    crate::outln!("Credential store:");
    let store = crate::app::credential_store(&ctx.config)?;
    match store.load(tastile_auth::DEFAULT_SERVICE, tastile_auth::DEFAULT_USER) {
        Ok(Some(_)) => crate::outln!("  credential: present (token not displayed)"),
        Ok(None) => crate::outln!("  credential: not set"),
        Err(e) => crate::outln!("  credential: error: {e}"),
    }
    crate::outln!();

    crate::outln!("API reachability:");
    // Probe /v1/tiles with a deliberately-invalid token to confirm the
    // endpoint is reachable. A 401/403 means "up and authenticating".
    let api = ApiClient::new(ApiConfig::new(&ctx.config.api_url)?)?;
    let probe = tastile_api::tiles::list_tiles(
        &api,
        &tastile_api::BearerToken::new("probe-only-token"),
        &tastile_api::tiles::ListTilesQuery::default(),
    )
    .await;
    match probe {
        Ok(_) => crate::outln!("  GET /v1/tiles: 200 (unexpected with a probe token)"),
        Err(tastile_api::ApiError::Http { status, message }) => {
            crate::outln!("  GET /v1/tiles: {status} {message}");
        }
        Err(e) => crate::outln!("  GET /v1/tiles: error: {e}"),
    }

    crate::outln!();
    crate::outln!("Done.");
    Ok(ExitCode::SUCCESS)
}

fn rustc_version_runtime() -> &'static str {
    option_env!("CARGO_PKG_RUST_VERSION").unwrap_or("unknown")
}

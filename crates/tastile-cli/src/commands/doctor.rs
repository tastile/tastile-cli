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
    // endpoint is up. A 401/403 means "up and authenticating".
    let api = ApiClient::new(ApiConfig::new(&ctx.config.api_url)?)?;
    let probe = tastile_api::tiles::list_tiles(
        &api,
        &tastile_api::BearerToken::new("probe-only-token"),
        &tastile_api::tiles::ListTilesQuery::default(),
    )
    .await;
    let api_up = match probe {
        Ok(_) => {
            crate::outln!("  GET /v1/tiles: 200 (unexpected with a probe token)");
            true
        }
        Err(tastile_api::ApiError::Http { status, message }) => {
            crate::outln!("  GET /v1/tiles: {status} {message}");
            matches!(status, 401 | 403)
        }
        Err(e) => {
            crate::outln!("  GET /v1/tiles: error: {e}");
            false
        }
    };
    crate::outln!();

    // Verify the stored credential against the live API instead of relying
    // on the reachability probe alone: an expired or revoked token must be
    // reported as an auth failure with a recovery hint (cli#35).
    crate::outln!("Authentication:");
    let mut auth_ok = api_up;
    if let Some(reason) = ctx.sign_in_blocker() {
        crate::outln!("  credential: {reason}");
        crate::outln!("  hint:       run `tastile auth login`");
        auth_ok = false;
    } else {
        let token = ctx.require_token()?;
        match tastile_api::tiles::list_tiles(
            &api,
            token,
            &tastile_api::tiles::ListTilesQuery::default(),
        )
        .await
        {
            Ok(_) => crate::outln!("  credential: accepted by GET /v1/tiles"),
            Err(tastile_api::ApiError::Http { status, .. }) if matches!(status, 401 | 403) => {
                crate::outln!("  credential: rejected by GET /v1/tiles ({status})");
                crate::outln!(
                    "  hint:       credential expired or revoked; run `tastile auth login`"
                );
                auth_ok = false;
            }
            Err(e) => {
                crate::outln!("  credential: probe failed: {e}");
                auth_ok = false;
            }
        }
    }
    crate::outln!();

    crate::outln!("Done.");
    Ok(if auth_ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

fn rustc_version_runtime() -> &'static str {
    option_env!("CARGO_PKG_RUST_VERSION").unwrap_or("unknown")
}

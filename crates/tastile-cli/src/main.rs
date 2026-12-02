//! `tastile` — command-line and TUI client for the Tastile v1 API.
//!
//! Run with no arguments to launch the TUI. Run with a subcommand to invoke
//! a single CLI operation and exit. See `docs/architecture.md` for the
//! overall design.
//!
//! Both the CLI subcommands and the TUI share [`app::AppContext`] and the
//! helper functions in [`app`] so the HTTP layer is implemented exactly
//! once.

#![doc(html_root_url = "https://docs.rs/tastile-cli/1.1.0")]

use std::process::ExitCode;

use clap::Parser;
use tracing::{error, info};

mod app;
mod cli;
mod commands;
mod output;
mod safety;
mod simple_input;
mod tracing_init;
mod tui;

use cli::{Cli, Command};

fn main() -> ExitCode {
    let cli = Cli::parse();

    if let Err(e) = tracing_init::init(cli.verbose) {
        eprintln!("warning: could not initialise tracing: {e}");
    }

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            error!("could not start tokio runtime: {e}");
            return ExitCode::FAILURE;
        }
    };

    let result = runtime.block_on(run(cli));
    match result {
        Ok(code) => code,
        Err(e) => {
            // `{e:#}` prints the whole anyhow chain, so the operator sees the
            // root cause (for example the credential-store backend error)
            // instead of only the outer context.
            error!("{e:#}");
            ExitCode::FAILURE
        }
    }
}

async fn run(cli: Cli) -> anyhow::Result<ExitCode> {
    info!("tastile {}", env!("CARGO_PKG_VERSION"));

    let cfg = tastile_config::load().unwrap_or_default();

    match cli.command {
        None => {
            let cfg = tastile_config::with_env_overrides(cfg);
            tui::run(cfg).await.map(|()| ExitCode::SUCCESS)
        }
        Some(Command::Auth(args)) => commands::auth::run(cfg, args).await,
        Some(Command::Doctor) => commands::doctor::run(cfg).await,
        Some(Command::Tiles(args)) => commands::tiles::run(cfg, args).await,
        Some(Command::Today(args)) => commands::today::run(cfg, args).await,
        Some(Command::Timeline(args)) => commands::timeline::run(cfg, args).await,
        Some(Command::Schedule(args)) => commands::schedule::run(cfg, args).await,
        Some(Command::SourceTiles(args)) => commands::source_tiles::run(cfg, args).await,
        Some(Command::Import(args)) => commands::import::run(cfg, args).await,
        Some(Command::Executions(args)) => commands::executions::run(cfg, args).await,
        Some(Command::Prompts(args)) => commands::prompts::run(cfg, args).await,
        Some(Command::Completions(args)) => commands::completions::run(args.shell),
        Some(Command::Version) => {
            crate::outln!("tastile {}", env!("CARGO_PKG_VERSION"));
            crate::outln!(
                "openapi: {} ({})",
                tastile_api::API_VERSION,
                tastile_api::API_TITLE
            );
            crate::outln!("wire:");
            crate::outln!("  GET    /v1/tiles");
            crate::outln!("  POST   /v1/schedule-definitions");
            crate::outln!("  GET    /v1/prompts/pending");
            crate::outln!("  POST   /v1/prompts");
            crate::outln!("  POST   /v1/prompts/{{id}}/resolve");
            crate::outln!("  POST   /v1/prompts/startup-recovery");
            crate::outln!("  GET    /v1/source-tiles");
            crate::outln!("  POST   /v1/source-tiles");
            crate::outln!("  GET    /v1/source-tiles/{{id}}");
            crate::outln!("  PUT    /v1/source-tiles/{{id}}");
            crate::outln!("  POST   /v1/source-tiles/{{id}}/cancel");
            crate::outln!("  GET    /v1/source-tiles/{{id}}/completion");
            crate::outln!("  GET    /v1/source-tiles/{{id}}/placements");
            crate::outln!("  POST   /v1/source-tiles/{{id}}/reflow");
            crate::outln!("  POST   /v1/placements/{{id}}/executions");
            crate::outln!("  POST   /v1/executions/{{id}}/pause");
            crate::outln!("  POST   /v1/executions/{{id}}/resume");
            crate::outln!("  POST   /v1/executions/{{id}}/finish");
            crate::outln!("  POST   /v1/auth/signout");
            Ok(ExitCode::SUCCESS)
        }
    }
}

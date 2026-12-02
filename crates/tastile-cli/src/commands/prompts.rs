//! `tastile prompts` — list / resolve / request / startup-recovery.

use std::process::ExitCode;

use anyhow::Result;

use crate::app::{self, AppContext, PromptResolution};
use crate::cli::{PromptsArgs, PromptsCommand};
use crate::output;

pub async fn run(cfg: tastile_config::Config, args: PromptsArgs) -> Result<ExitCode> {
    let ctx = AppContext::load(cfg)?;
    match args.sub {
        PromptsCommand::List { json } => list(&ctx, json).await,
        PromptsCommand::Resolve {
            id,
            all,
            resolution,
            note,
            json,
        } => resolve(&ctx, id, all, &resolution, note, json).await,
        PromptsCommand::Request { kind, note, json } => request(&ctx, kind, note, json).await,
        PromptsCommand::StartupRecovery {
            id,
            resolution,
            note,
            json,
        } => startup_recovery(&ctx, id, &resolution, note, json).await,
    }
}

async fn list(ctx: &AppContext, json: bool) -> Result<ExitCode> {
    let prompts = app::list_pending_prompts(ctx).await?;
    if prompts.is_empty() {
        crate::outln!("(no pending prompts)");
        return Ok(ExitCode::SUCCESS);
    }
    if json {
        crate::outln!("{}", serde_json::to_string_pretty(&prompts)?);
    } else {
        output::print_prompts_table(&prompts);
        // The pending list is ordered oldest first; take the minimum
        // defensively so a backlog's age is surfaced even if a server
        // returns pages out of order (cli#38).
        if let Some(oldest) = prompts.iter().min_by_key(|p| p.created_at) {
            crate::outln!(
                "{} pending prompt(s); oldest since {}",
                prompts.len(),
                oldest.created_at.format("%Y-%m-%d %H:%M")
            );
        }
    }
    Ok(ExitCode::SUCCESS)
}

async fn resolve(
    ctx: &AppContext,
    id: Option<uuid::Uuid>,
    all: bool,
    resolution: &str,
    note: Option<String>,
    json: bool,
) -> Result<ExitCode> {
    let r = PromptResolution::from_str(resolution)?;
    if all {
        return resolve_all(ctx, r, note, json).await;
    }
    let id = id.expect("clap requires a prompt id unless --all is given");
    let resp = app::resolve_prompt(ctx, id, r, note).await?;
    if json {
        crate::outln!("{}", serde_json::to_string_pretty(&resp)?);
    } else {
        crate::outln!("✓ Resolved prompt.");
        output::print_command_response(&resp);
    }
    Ok(ExitCode::SUCCESS)
}

async fn resolve_all(
    ctx: &AppContext,
    resolution: PromptResolution,
    note: Option<String>,
    json: bool,
) -> Result<ExitCode> {
    let outcome = app::resolve_all_pending_prompts(ctx, resolution, note).await?;
    if json {
        crate::outln!("{}", serde_json::to_string_pretty(&outcome)?);
    } else {
        crate::outln!("✓ Resolved {} pending prompt(s).", outcome.resolved);
        for failure in &outcome.failed {
            eprintln!("  failed {}: {}", failure.prompt_id, failure.error);
        }
        if !outcome.failed.is_empty() {
            eprintln!(
                "{} prompt(s) could not be resolved; re-run `tastile prompts list` and resolve them individually.",
                outcome.failed.len()
            );
        }
    }
    Ok(if outcome.failed.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

async fn request(
    ctx: &AppContext,
    kind: i32,
    note: Option<String>,
    json: bool,
) -> Result<ExitCode> {
    let resp = app::request_prompt(ctx, kind, note).await?;
    if json {
        crate::outln!("{}", serde_json::to_string_pretty(&resp)?);
    } else {
        crate::outln!("✓ Prompt requested.");
        output::print_command_response(&resp);
    }
    Ok(ExitCode::SUCCESS)
}

async fn startup_recovery(
    ctx: &AppContext,
    id: uuid::Uuid,
    resolution: &str,
    note: Option<String>,
    json: bool,
) -> Result<ExitCode> {
    let r = PromptResolution::from_str(resolution)?;
    let resp = app::respond_startup_recovery(ctx, id, r, note).await?;
    if json {
        crate::outln!("{}", serde_json::to_string_pretty(&resp)?);
    } else {
        crate::outln!("✓ Startup-recovery acknowledged.");
        output::print_command_response(&resp);
    }
    Ok(ExitCode::SUCCESS)
}

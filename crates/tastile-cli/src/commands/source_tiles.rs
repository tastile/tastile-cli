//! `tastile source-tiles` — list / create / get / update / cancel /
//! completion / placements / reflow source tiles.
//!
//! All HTTP work goes through `crate::app::*`. Every mutating command
//! sends a request through the shared guarded `app::*` service layer, and
//! every mutating command either previews its scope (`--dry-run`) or reads
//! the resulting state back from the server.

use std::fs;
use std::process::ExitCode;

use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, Duration, NaiveDate, Utc};
use serde_json::Value;
use uuid::Uuid;

use crate::app::{self, AppContext, CreateSourceTileDraft};
use crate::cli::{SourceTilesArgs, SourceTilesCommand};
use crate::output;
use crate::simple_input::{self, ScheduleInput};

pub async fn run(cfg: tastile_config::Config, args: SourceTilesArgs) -> Result<ExitCode> {
    let ctx = AppContext::load(cfg)?;
    match args.sub {
        SourceTilesCommand::List { json } => list(&ctx, json).await,
        SourceTilesCommand::Create {
            from_json,
            title,
            once,
            daily,
            weekly,
            days,
            start_date,
            utc_offset,
            exclude,
            duration,
            window_minutes,
            horizon_days,
            priority,
            monthly,
            monthly_day,
            monthly_week,
            monthly_dow,
        } => {
            create(
                &ctx,
                from_json,
                title,
                once,
                daily,
                weekly,
                days,
                start_date,
                utc_offset,
                exclude,
                duration,
                window_minutes,
                horizon_days,
                priority,
                monthly,
                monthly_day,
                monthly_week,
                monthly_dow,
            )
            .await
        }
        SourceTilesCommand::Get { id, json } => get(&ctx, id, json).await,
        SourceTilesCommand::Update {
            id,
            from_json,
            dry_run,
            expect_revision,
        } => update(&ctx, id, from_json, dry_run, expect_revision).await,
        SourceTilesCommand::Cancel {
            id,
            reason_code,
            dry_run,
            expect_revision,
        } => cancel(&ctx, id, reason_code, dry_run, expect_revision).await,
        SourceTilesCommand::Completion { id, json } => completion(&ctx, id, json).await,
        SourceTilesCommand::Placements { id, json } => placements(&ctx, id, json).await,
        SourceTilesCommand::Reflow {
            id,
            from,
            to,
            dry_run,
            estimate,
            expect_revision,
        } => reflow(&ctx, id, from, to, dry_run, estimate, expect_revision).await,
    }
}

async fn list(ctx: &AppContext, json: bool) -> Result<ExitCode> {
    let items = app::list_source_tiles(ctx, None).await?;
    if json {
        crate::outln!("{}", serde_json::to_string_pretty(&items)?);
    } else if items.is_empty() {
        crate::outln!("(no source tiles)");
    } else {
        output::print_source_tiles_table(&items);
        crate::outln!("{} source tile(s)", items.len());
    }
    Ok(ExitCode::SUCCESS)
}

#[allow(clippy::too_many_arguments)]
async fn create(
    ctx: &AppContext,
    from_json: Option<String>,
    title: Option<String>,
    once: Option<String>,
    daily: Option<String>,
    weekly: Option<String>,
    days: Option<String>,
    start_date: Option<String>,
    utc_offset: Option<i32>,
    exclude: Vec<String>,
    duration: i64,
    window_minutes: i64,
    horizon_days: i64,
    priority: i32,
    monthly: Option<String>,
    monthly_day: Option<u8>,
    monthly_week: Option<String>,
    monthly_dow: Option<String>,
) -> Result<ExitCode> {
    if duration <= 0 {
        bail!("--duration must be a positive number of minutes");
    }
    if horizon_days <= 0 {
        bail!("--horizon-days must be a positive number of days");
    }

    let draft = match from_json {
        Some(path) => load_draft(&path).context("could not load --from-json draft")?,
        None => {
            let title = title.ok_or_else(|| {
                anyhow!(
                    "provide --title together with a schedule (--once, --daily, --weekly or --monthly), \
                     or use --from-json"
                )
            })?;
            if once.is_some()
                && (start_date.is_some() || utc_offset.is_some() || !exclude.is_empty())
            {
                bail!(
                    "--start-date, --utc-offset, and --exclude apply only to recurring --daily, --weekly or --monthly schedules; --once already contains an exact instant"
                );
            }
            let schedule = build_schedule_input(
                once,
                daily,
                weekly,
                days,
                start_date,
                utc_offset,
                monthly,
                monthly_day,
                monthly_week,
                monthly_dow,
            )?;
            for date in &exclude {
                parse_excluded_date(date)?;
            }
            // `starts_at` is computed with this same fixed offset. Pass it
            // explicitly as well so Core does not substitute an owner
            // profile timezone when the operator omits `--utc-offset`.
            let generation_offset = generation_offset(&schedule, utc_offset);
            let generation_plan =
                simple_input::build_generation(&schedule, &exclude, generation_offset);
            crate::outln!("schedule: {}", generation_plan.summary);
            if !exclude.is_empty() {
                crate::outln!("excluded dates: {}", exclude.join(", "));
            }
            let mut draft = CreateSourceTileDraft::minimal(title);
            draft.generation = Some(generation_plan.generation);
            draft.window = Some(simple_input::window_from_minutes(window_minutes)?);
            draft.priority = priority;
            draft.required_duration_ms = duration
                .checked_mul(simple_input::MINUTE_MS)
                .ok_or_else(|| anyhow!("--duration is too large"))?;
            draft.horizon_end = horizon_end(draft.horizon_start, horizon_days)?;
            crate::outln!(
                "horizon: {} .. {} ({horizon_days} day(s) from create time; \
                 Core materializes occurrences whose placement window overlaps it)",
                draft.horizon_start.to_rfc3339(),
                draft.horizon_end.to_rfc3339()
            );
            draft
        }
    };

    let resp = app::create_source_tile_draft(ctx, &draft).await?;
    crate::outln!("✓ Created source tile.");
    output::print_command_response(&resp);
    // The create response carries the new source id in `aggregate_meta`;
    // read its detail once so the credential's owner pin is established
    // even when the guard probe saw an empty tile list.
    if let Some(source_tile_id) = resp
        .aggregate_meta
        .as_ref()
        .and_then(|meta| meta.get("source_tile_id"))
        .and_then(serde_json::Value::as_str)
        .and_then(|raw| Uuid::parse_str(raw).ok())
    {
        app::confirm_owner_from_source_tile(ctx, source_tile_id).await?;
    } else {
        tracing::warn!(
            "create response carried no aggregate_meta.source_tile_id; \
             the credential owner pin was not refreshed by this write"
        );
    }
    Ok(ExitCode::SUCCESS)
}

/// `--horizon-days` maps to the absolute `[start, end)` materialization
/// span Core expects (v1/14 §16): `end = start + DAYS days`, anchored at
/// the draft's `horizon_start` (the create time for convenience input).
fn horizon_end(start: DateTime<Utc>, days: i64) -> Result<DateTime<Utc>> {
    let horizon = Duration::try_days(days).ok_or_else(|| anyhow!("--horizon-days is too large"))?;
    start
        .checked_add_signed(horizon)
        .ok_or_else(|| anyhow!("--horizon-days exceeds the representable date range"))
}

/// Turn the convenience flags into a recurrence the contract can express.
#[allow(clippy::too_many_arguments)]
fn build_schedule_input(
    once: Option<String>,
    daily: Option<String>,
    weekly: Option<String>,
    days: Option<String>,
    start_date: Option<String>,
    utc_offset: Option<i32>,
    monthly: Option<String>,
    monthly_day: Option<u8>,
    monthly_week: Option<String>,
    monthly_dow: Option<String>,
) -> Result<ScheduleInput> {
    if [
        once.is_some(),
        daily.is_some(),
        weekly.is_some(),
        monthly.is_some(),
    ]
    .into_iter()
    .filter(|set| *set)
    .count()
        > 1
    {
        bail!("choose exactly one of --once, --daily, --weekly or --monthly");
    }
    if once.is_some() && (days.is_some() || start_date.is_some() || utc_offset.is_some()) {
        bail!("--days, --start-date and --utc-offset apply only to --daily, --weekly or --monthly");
    }
    if daily.is_some() && days.is_some() {
        bail!("--days is only valid with --weekly");
    }
    let offset = utc_offset.unwrap_or(0);
    if let Some(raw) = once {
        let at = DateTime::parse_from_rfc3339(raw.trim())
            .map_err(|_| anyhow!("invalid --once timestamp `{raw}`; expected RFC 3339"))?
            .with_timezone(&Utc);
        return Ok(ScheduleInput::OneTime { at });
    }
    let date = match start_date {
        Some(raw) => NaiveDate::parse_from_str(raw.trim(), "%Y-%m-%d")
            .map_err(|_| anyhow!("invalid --start-date `{raw}`; expected YYYY-MM-DD"))?,
        None => (Utc::now() + Duration::minutes(i64::from(offset))).date_naive(),
    };
    if let Some(raw) = daily {
        let time = simple_input::parse_clock(&raw)?;
        let anchor = simple_input::local_instant(date, time, offset)?;
        return Ok(ScheduleInput::Daily { anchor });
    }
    if let Some(raw) = weekly {
        let time = simple_input::parse_clock(&raw)?;
        let days_raw =
            days.ok_or_else(|| anyhow!("--weekly needs --days, for example --days mon,wed,fri"))?;
        let weekdays = simple_input::parse_weekdays(&days_raw)?;
        let anchor = simple_input::local_instant(date, time, offset)?;
        return Ok(ScheduleInput::Weekly { anchor, weekdays });
    }
    if let Some(raw) = monthly {
        let time = simple_input::parse_clock(&raw)?;
        let anchor = simple_input::local_instant(date, time, offset)?;
        let rule =
            parse_monthly_rule(monthly_day, monthly_week.as_deref(), monthly_dow.as_deref())?;
        return Ok(ScheduleInput::Monthly { anchor, rule });
    }
    bail!(
        "specify a schedule: --once RFC3339, --daily HH:MM, --weekly HH:MM --days mon,wed or --monthly HH:MM with a monthly rule"
    )
}

/// Resolve the monthly rule flags into a contract `monthly_rule` selector.
/// Exactly one of `--monthly-day` or the `--monthly-week` + `--monthly-dow`
/// pair must be given.
fn parse_monthly_rule(
    day: Option<u8>,
    week: Option<&str>,
    dow: Option<&str>,
) -> Result<simple_input::MonthlyRuleSpec> {
    match (day, week, dow) {
        (Some(day), None, None) => {
            if !(1..=31).contains(&day) {
                bail!("--monthly-day must be between 1 and 31");
            }
            Ok(simple_input::MonthlyRuleSpec::ByDay(day))
        }
        (None, Some(week_raw), Some(dow_raw)) => {
            let week_of_month = match week_raw.trim().to_ascii_lowercase().as_str() {
                "last" => 5u8,
                other => other
                    .parse::<u8>()
                    .ok()
                    .filter(|w| (1..=5).contains(w))
                    .ok_or_else(|| {
                        anyhow!("invalid --monthly-week `{week_raw}`; expected 1..=5 or `last`")
                    })?,
            };
            let weekday = simple_input::Weekday::parse(dow_raw)?;
            Ok(simple_input::MonthlyRuleSpec::ByWeekday {
                week: week_of_month,
                weekday,
            })
        }
        _ => bail!(
            "--monthly needs exactly one rule: --monthly-day N (1..=31), \
             or --monthly-week N|last together with --monthly-dow mon|tue|wed|thu|fri|sat|sun"
        ),
    }
}

fn generation_offset(schedule: &ScheduleInput, requested_offset: Option<i32>) -> Option<i32> {
    match schedule {
        ScheduleInput::OneTime { .. } => None,
        ScheduleInput::Daily { .. }
        | ScheduleInput::Weekly { .. }
        | ScheduleInput::Monthly { .. } => Some(requested_offset.unwrap_or(0)),
    }
}

fn parse_excluded_date(raw: &str) -> Result<()> {
    NaiveDate::parse_from_str(raw.trim(), "%Y-%m-%d")
        .map_err(|_| anyhow!("invalid --exclude date `{raw}`; expected YYYY-MM-DD"))?;
    Ok(())
}

async fn get(ctx: &AppContext, id: Uuid, json: bool) -> Result<ExitCode> {
    let detail = app::show_source_tile(ctx, id).await?;
    if json {
        crate::outln!("{}", serde_json::to_string_pretty(&detail)?);
    } else {
        output::print_source_tile_detail(&detail);
    }
    Ok(ExitCode::SUCCESS)
}

async fn update(
    ctx: &AppContext,
    id: Uuid,
    from_json: Option<String>,
    dry_run: bool,
    expect_revision: Option<i64>,
) -> Result<ExitCode> {
    let Some(path) = from_json else {
        bail!(
            "update requires --from-json PATH: a partial JSON patch. Fields you omit are              preserved from the server's stored definition (v1/14 §17), explicit `null`              clears nullable fields, `[]` clears collections, and `horizon` must be              supplied because Core never persists it"
        );
    };
    let patch = read_draft_value(&path).context("could not load update patch")?;
    let permit = if !dry_run {
        // Refuse ambiguous/operational targets before the authenticated
        // pre-read used to merge the patch. The permit is then reused for the
        // mutation so the expensive identity probe runs only once.
        Some(app::guard_write(ctx).await?)
    } else {
        None
    };
    let current = app::show_source_tile(ctx, id).await?;
    let merged = app::merge_source_tile_update(&current, &patch)?;
    let diffs = app::diff_source_tile_update(&current, &merged);
    output::print_diff(&diffs);
    crate::outln!(
        "impact: {} occurrence(s) / {} placement(s) currently derived; Core recomputes them on update",
        current.occurrences.len(),
        current.placements.len()
    );
    crate::outln!(
        "note: `horizon` is a materialization input Core never persists (sent, not diffed);          relation refs read back normalized to `existing` — re-author `local` refs explicitly (v1/14 §17-2)"
    );
    if dry_run {
        crate::outln!("Dry run: no write sent.");
        return Ok(ExitCode::SUCCESS);
    }
    let permit = permit.ok_or_else(|| anyhow!("update apply requires write preflight"))?;
    let revision = expect_revision.unwrap_or(current.source.revision);
    let resp =
        app::update_source_tile_with_permit(ctx, id, merged, Some(revision), &permit).await?;
    crate::outln!("✓ Updated source tile.");
    output::print_command_response(&resp);
    output::print_readback(&app::read_back(ctx, id).await?);
    Ok(ExitCode::SUCCESS)
}

async fn cancel(
    ctx: &AppContext,
    id: Uuid,
    reason_code: i32,
    dry_run: bool,
    expect_revision: Option<i64>,
) -> Result<ExitCode> {
    let permit = if !dry_run {
        // Gate the target before reading the impact preview on an apply path.
        Some(app::guard_write(ctx).await?)
    } else {
        None
    };
    let impact = app::placement_impact(ctx, id, None).await?;
    output::print_impact("cancel", &impact);
    if dry_run {
        crate::outln!("Dry run: no write sent.");
        return Ok(ExitCode::SUCCESS);
    }
    let permit = permit.ok_or_else(|| anyhow!("cancel apply requires write preflight"))?;
    let resp =
        app::cancel_source_tile_with_permit(ctx, id, reason_code, expect_revision, &permit).await?;
    crate::outln!("✓ Cancelled source tile.");
    output::print_command_response(&resp);
    output::print_readback(&app::read_back(ctx, id).await?);
    Ok(ExitCode::SUCCESS)
}

async fn completion(ctx: &AppContext, id: Uuid, json: bool) -> Result<ExitCode> {
    let v = app::source_tile_completion(ctx, id).await?;
    // Completion is opaque nested JSON (tasks + time_requirements tree);
    // keep the machine-readable mode compact for piping.
    if json {
        crate::outln!("{}", serde_json::to_string(&v)?);
    } else {
        crate::outln!("{}", serde_json::to_string_pretty(&v)?);
    }
    Ok(ExitCode::SUCCESS)
}

async fn placements(ctx: &AppContext, id: Uuid, json: bool) -> Result<ExitCode> {
    let items = tastile_api::list_all_source_tile_placements(ctx, ctx.require_token()?, id)
        .await
        .context("list_source_tile_placements failed")?;
    if json {
        crate::outln!("{}", serde_json::to_string_pretty(&items)?);
    } else if items.is_empty() {
        crate::outln!("(no placements)");
    } else {
        output::print_placements_table(&items);
        crate::outln!("{} placement(s)", items.len());
    }
    Ok(ExitCode::SUCCESS)
}

async fn reflow(
    ctx: &AppContext,
    id: Uuid,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    dry_run: bool,
    estimate: bool,
    expect_revision: Option<i64>,
) -> Result<ExitCode> {
    if from >= to {
        bail!("--from must be earlier than --to");
    }
    let permit = if !dry_run {
        // Gate the target before reading the impact preview on an apply path.
        Some(app::guard_write(ctx).await?)
    } else {
        None
    };
    let impact = app::placement_impact(ctx, id, Some((from, to))).await?;
    if dry_run {
        if estimate {
            crate::outln!(
                "== Local impact estimate (--estimate) ==\n\
                 This is a local overlap count, NOT the server's reflow \
                 decision. Do not use it as an apply gate."
            );
            output::print_impact("reflow", &impact);
            crate::outln!("Dry run: no write sent.");
            return Ok(ExitCode::SUCCESS);
        }
        match app::reflow_source_tile_preview(
            ctx,
            id,
            tastile_api::Span {
                start: from,
                end: to,
            },
            expect_revision,
        )
        .await?
        {
            app::ReflowPreview::Faithful(resp) => {
                // The server preview is the authoritative change
                // prediction: it ran the real reflow in a rolled-back
                // transaction, so its placements, restorations,
                // replacements, and blocked (unplaced) records are exactly
                // what apply would produce.  Print it first and label the
                // local count summary as reference-only.
                crate::outln!(
                    "== Server reflow preview (authoritative) ==\n\
                     The server ran the real reflow inside a rolled-back \
                     transaction. Everything below is the predicted apply \
                     result; nothing was written."
                );
                output::print_command_response(&resp);
                crate::outln!(
                    "== Local impact estimate (reference only) ==\n\
                     Counts above the server preview are a local overlap \
                     estimate, NOT the server's decision."
                );
                output::print_impact("reflow", &impact);
                crate::outln!("Dry run: no write sent.");
                return Ok(ExitCode::SUCCESS);
            }
            app::ReflowPreview::Unavailable { status } => {
                let reason = match status {
                    403 => "credential lacks the write scope the preview endpoint requires",
                    404 => {
                        "preview endpoint is unavailable on this server (pre-#413 Core) \
                         or the source tile was not found"
                    }
                    _ => "unexpected status",
                };
                bail!(
                    "cannot produce a faithful reflow preview: {reason} (HTTP {status}). \
                     Re-run with --estimate for a local impact estimate only, \
                     which is not the server's decision."
                );
            }
        }
    }
    let permit = permit.ok_or_else(|| anyhow!("reflow apply requires write preflight"))?;
    crate::outln!("Local impact estimate (reference only; the server decides on apply):");
    output::print_impact("reflow", &impact);
    let resp = app::reflow_source_tile_with_permit(
        ctx,
        id,
        tastile_api::Span {
            start: from,
            end: to,
        },
        expect_revision,
        &permit,
    )
    .await?;
    crate::outln!("✓ Reflow dispatched.");
    output::print_command_response(&resp);
    output::print_readback(&app::read_back(ctx, id).await?);
    Ok(ExitCode::SUCCESS)
}

fn load_draft(path: &str) -> Result<CreateSourceTileDraft> {
    Ok(serde_json::from_value(read_draft_value(path)?)?)
}

fn read_draft_value(path: &str) -> Result<Value> {
    let text = if path == "-" {
        use std::io::Read as _;
        let mut buf = String::new();
        std::io::stdin().read_to_string(&mut buf)?;
        buf
    } else {
        fs::read_to_string(path).with_context(|| format!("reading draft from `{path}`"))?
    };
    serde_json::from_str(&text).context("draft must be valid JSON")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monthly_by_day_builds_the_contract_rule() {
        let input = build_schedule_input(
            None,
            None,
            None,
            None,
            Some("2026-11-20".to_string()),
            Some(540),
            Some("09:00".to_string()),
            Some(15),
            None,
            None,
        )
        .unwrap();
        match input {
            ScheduleInput::Monthly {
                rule: simple_input::MonthlyRuleSpec::ByDay(15),
                ..
            } => {}
            other => panic!("unexpected schedule input: {other:?}"),
        }
        let plan = simple_input::build_generation(&input, &[], Some(540));
        assert_eq!(plan.generation["kind"], serde_json::json!(3));
        assert_eq!(
            plan.generation["monthly_rule"]["kind"],
            serde_json::json!(0)
        );
        assert_eq!(
            plan.generation["monthly_rule"]["day_of_month"],
            serde_json::json!(15)
        );
        assert!(plan.generation.get("interval_ms").is_none());
    }

    #[test]
    fn monthly_by_weekday_builds_the_contract_rule() {
        let input = build_schedule_input(
            None,
            None,
            None,
            None,
            Some("2026-11-20".to_string()),
            Some(540),
            Some("09:00".to_string()),
            None,
            Some("last".to_string()),
            Some("fri".to_string()),
        )
        .unwrap();
        match input {
            ScheduleInput::Monthly {
                rule:
                    simple_input::MonthlyRuleSpec::ByWeekday {
                        week: 5,
                        weekday: simple_input::Weekday::Fri,
                    },
                ..
            } => {}
            other => panic!("unexpected schedule input: {other:?}"),
        }
        let plan = simple_input::build_generation(&input, &[], Some(540));
        assert_eq!(plan.generation["kind"], serde_json::json!(3));
        assert_eq!(
            plan.generation["monthly_rule"]["kind"],
            serde_json::json!(1)
        );
        assert_eq!(
            plan.generation["monthly_rule"]["week_of_month"],
            serde_json::json!(5)
        );
        assert_eq!(
            plan.generation["monthly_rule"]["weekday"],
            serde_json::json!(5)
        );
    }

    #[test]
    fn monthly_requires_exactly_one_rule() {
        let no_rule = build_schedule_input(
            None,
            None,
            None,
            None,
            None,
            None,
            Some("09:00".to_string()),
            None,
            None,
            None,
        );
        assert!(no_rule.is_err());
        let week_without_dow = build_schedule_input(
            None,
            None,
            None,
            None,
            None,
            None,
            Some("09:00".to_string()),
            None,
            Some("2".to_string()),
            None,
        );
        assert!(week_without_dow.is_err());
        let bad_day = build_schedule_input(
            None,
            None,
            None,
            None,
            None,
            None,
            Some("09:00".to_string()),
            Some(0),
            None,
            None,
        );
        assert!(bad_day.is_err());
        let bad_week = build_schedule_input(
            None,
            None,
            None,
            None,
            None,
            None,
            Some("09:00".to_string()),
            None,
            Some("6".to_string()),
            Some("mon".to_string()),
        );
        assert!(bad_week.is_err());
    }

    #[test]
    fn once_parses_an_exact_instant() {
        let input = build_schedule_input(
            Some("2026-11-20T09:00:00Z".to_string()),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        assert!(matches!(input, ScheduleInput::OneTime { .. }));
    }

    #[test]
    fn conflicting_recurrence_flags_are_rejected() {
        let err = build_schedule_input(
            None,
            Some("09:00".to_string()),
            Some("10:00".to_string()),
            Some("mon".to_string()),
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap_err();
        assert!(err.to_string().contains("choose exactly one"));
    }

    #[test]
    fn recurring_input_defaults_to_an_explicit_utc_offset() {
        let schedule = build_schedule_input(
            None,
            Some("09:00".to_string()),
            None,
            None,
            Some("2026-11-20".to_string()),
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(generation_offset(&schedule, None), Some(0));
    }

    #[test]
    fn weekly_requires_days() {
        let err = build_schedule_input(
            None,
            None,
            Some("09:00".to_string()),
            None,
            Some("2026-11-20".to_string()),
            Some(540),
            None,
            None,
            None,
            None,
        )
        .unwrap_err();
        assert!(err.to_string().contains("--days"));
    }

    #[test]
    fn weekly_with_days_builds_the_mask() {
        let input = build_schedule_input(
            None,
            None,
            Some("09:00".to_string()),
            Some("mon,wed,fri".to_string()),
            Some("2026-11-20".to_string()),
            Some(540),
            None,
            None,
            None,
            None,
        )
        .unwrap();
        match input {
            ScheduleInput::Weekly { weekdays, .. } => {
                assert_eq!(weekdays.len(), 3);
            }
            other => panic!("unexpected schedule input: {other:?}"),
        }
    }

    #[test]
    fn excluded_dates_are_validated() {
        assert!(parse_excluded_date("2026-12-25").is_ok());
        assert!(parse_excluded_date("25/12/2026").is_err());
    }

    #[test]
    fn horizon_end_is_start_plus_exact_days() {
        let start = DateTime::parse_from_rfc3339("2026-11-20T09:30:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let end = horizon_end(start, 30).unwrap();
        // The span is anchored at the start instant, not at midnight:
        // 30 days means 30 * 24h, matching Core's absolute instant span.
        assert_eq!(end - start, Duration::days(30));
        assert_eq!(end.to_rfc3339(), "2026-12-20T09:30:00+00:00");
    }

    #[test]
    fn horizon_end_rejects_unrepresentable_spans() {
        let start = DateTime::UNIX_EPOCH;
        assert!(horizon_end(start, i64::MAX).is_err());
    }
}

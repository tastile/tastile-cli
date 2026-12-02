//! `tastile import` — owner definition artifact import (core#410 / cli#54).
//!
//! Consumes the versioned JSON artifact produced by `export_owner_defs`
//! (tastile-core `crates-v1/cli`, `schema_version = 1`). `preview` parses
//! the artifact, refuses closed on semantics the write shape cannot
//! express, and diffs the artifact's sources against the remote owner so
//! the operator sees exactly what an apply would create or replace.
//!
//! Apply identity: the server assigns fresh `source_tile_id`s on create
//! and never persists `source_client_local_id` (v1/14 §17-5), so remote
//! matching uses `tile.external_id` — the artifact's own value when
//! present, otherwise a stamped `tastile-import:<source_tile_id>` key.
//! Writes carry deterministic idempotency keys derived from the target
//! owner + artifact source, so a retried apply replays stored responses
//! instead of duplicating tiles.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::process::ExitCode;

use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::Value;
use uuid::Uuid;

use crate::app::AppContext;
use crate::cli::{ImportArgs, ImportCommand};
use tastile_api::CommandResponse;
use tastile_api::source_tiles::{
    CreateSourceScheduleDefinition, CreateSourceTilePayload, CreateSourceTileRequest,
    SourceScheduleDefinition, SourceTileDefinition, SourceTileRead, Span, UpdateSourceTilePayload,
};

/// Artifact `schema_version` produced by `export_owner_defs`.
const SUPPORTED_SCHEMA_VERSION: u32 = 1;

/// Normalized-row columns whose non-null value marks semantics the
/// write-shaped `SourceTileDefinition` cannot round-trip (core#410 §
/// Lossless 評価). Presence of any of these in the escape section refuses
/// the import rather than silently dropping the meaning.
const UNREPRESENTABLE_COLUMNS: &[&str] = &[
    "baseline_inside_window_ref_id",
    "inside_scope_kind",
    "value_inside_scope",
    "pick_at_moment_kind",
    "pick_at_moment_value",
    "scope_gap_left_pick_at",
    "scope_gap_right_pick_at",
    "left_anchor_pick_at",
    "right_anchor_pick_at",
];

/// Escape-section tables that exist only for semantics outside the write
/// shape. Any row at all is unrepresentable.
const UNREPRESENTABLE_TABLES: &[&str] = &["v1_flow_signal", "v1_flow_candidate_output_companion"];

#[derive(Debug, Deserialize)]
struct Artifact {
    schema_version: u32,
    owner_id: Uuid,
    #[serde(default)]
    #[allow(dead_code)]
    generated_at: Option<DateTime<Utc>>,
    #[serde(default)]
    sources: Vec<SourceExport>,
    #[serde(default)]
    flows: BTreeMap<String, Vec<Value>>,
    #[serde(default)]
    conditions: BTreeMap<String, Vec<Value>>,
    #[serde(default)]
    relations: BTreeMap<String, Vec<Value>>,
    #[serde(default)]
    windows: BTreeMap<String, Vec<Value>>,
    #[serde(default)]
    #[allow(dead_code)]
    runtime_snapshot: Value,
}

#[derive(Debug, Deserialize)]
struct SourceExport {
    source_tile_id: Uuid,
    write: WriteShape,
    #[serde(default)]
    raw: BTreeMap<String, Vec<Value>>,
}

#[derive(Debug, Deserialize)]
struct WriteShape {
    source: SourceTileRead,
    #[serde(default)]
    definition: Option<SourceTileDefinition>,
}

/// One import plan entry: what `apply` would do with an artifact source.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PlanAction {
    /// No remote source tile carries this `source_tile_id`.
    Create,
    /// Remote tile exists and its stored write shape already matches.
    Unchanged,
    /// Remote tile exists with a different stored definition.
    Update { remote_revision: i64 },
    /// Remote tile exists but is CANCELLED (`source_state = 3`).
    Revive { remote_revision: i64 },
}

struct PlanEntry {
    source_tile_id: Uuid,
    title: String,
    action: PlanAction,
    /// Remote tile id when the source already exists remotely.
    remote_id: Option<Uuid>,
    /// `true` when matched via `external_id` (imported lineage).
    via_external_id: bool,
}

pub async fn run(cfg: tastile_config::Config, args: ImportArgs) -> Result<ExitCode> {
    let ctx = AppContext::load(cfg)?;
    match args.sub {
        ImportCommand::Preview { artifact, json } => preview(&ctx, &artifact, json).await,
        ImportCommand::Apply {
            artifact,
            horizon_days,
            horizon_start,
            horizon_end,
            dry_run,
            json,
        } => {
            apply(
                &ctx,
                &artifact,
                horizon_days,
                horizon_start.as_deref(),
                horizon_end.as_deref(),
                dry_run,
                json,
            )
            .await
        }
    }
}

/// `external_id` stamped on created tiles when the artifact carries none.
/// The server assigns fresh `source_tile_id`s and never persists
/// `source_client_local_id` (v1/14 §17-5), so this stable key is what
/// lets a later preview/apply recognise an already-imported tile.
fn stamped_external_id(source_tile_id: Uuid) -> String {
    format!("tastile-import:{source_tile_id}")
}

/// External-id candidates for remote matching, most specific first: the
/// artifact's own `external_id` (when present), then the stamped
/// fallback. A tile imported before the artifact gained an
/// `external_id` still matches via the stamped key, and the follow-up
/// update rewrites the field to the artifact value.
fn external_id_candidates(source: &SourceExport) -> Vec<String> {
    let mut keys = Vec::new();
    if let Some(ext) = &source.write.source.external_id {
        keys.push(ext.clone());
    }
    let stamped = stamped_external_id(source.source_tile_id);
    if !keys.iter().any(|k| k == &stamped) {
        keys.push(stamped);
    }
    keys
}

/// Deterministic idempotency key for one import write. The server
/// replays the stored `CommandResponse` for a repeated key + identical
/// request, so a retried apply cannot duplicate tiles; the key embeds
/// the target owner because `v1_idempotency` is keyed globally.
fn import_idempotency_key(
    target_owner: Uuid,
    artifact_owner: Uuid,
    remote_id: Uuid,
    op: &str,
) -> Uuid {
    Uuid::new_v5(
        &Uuid::NAMESPACE_URL,
        format!("tastile-cli-import:{target_owner}:{artifact_owner}:{remote_id}:{op}").as_bytes(),
    )
}

/// Resolve the target owner for idempotency keys: remote rows carry it,
/// otherwise the pinned credential owner, otherwise the credential
/// subject (file-backed credentials store the owner UUID there).
fn target_owner_id(ctx: &AppContext, remote: &[SourceTileRead]) -> Option<Uuid> {
    remote
        .first()
        .map(|tile| tile.owner_id)
        .or_else(|| ctx.credential_owner_id())
        .or_else(|| ctx.subject.as_deref().and_then(|s| Uuid::parse_str(s).ok()))
}

/// How one artifact source maps onto the remote owner.
struct Classified {
    action: PlanAction,
    /// Remote tile id writes must target; `None` for create.
    remote_id: Option<Uuid>,
    /// Remote `plan_id` for update payloads (create learns it from
    /// `aggregate_meta` instead).
    remote_plan_id: Option<Uuid>,
    /// `true` when the match came from `external_id` rather than the
    /// artifact `source_tile_id` (fresh-import lineage: revision
    /// comparison is meaningless, so these always update).
    via_external_id: bool,
    /// External-id key that matched, preserved on update so later
    /// imports keep matching.
    matched_external_id: Option<String>,
}

/// Diff every artifact source against the remote owner. Shared by
/// `preview` (display) and `apply` (writes) so both agree on the plan.
fn classify_sources(
    artifact: &Artifact,
    remote: &[SourceTileRead],
) -> Result<BTreeMap<Uuid, Classified>> {
    let remote_by_id: BTreeMap<Uuid, &SourceTileRead> =
        remote.iter().map(|t| (t.source_tile_id, t)).collect();
    let mut remote_by_external_id: BTreeMap<&str, &SourceTileRead> = BTreeMap::new();
    for tile in remote {
        if let Some(ext) = &tile.external_id {
            remote_by_external_id.insert(ext.as_str(), tile);
        }
    }

    let mut out = BTreeMap::new();
    // A remote tile may only be claimed once: two artifact sources
    // resolving to the same remote id would silently overwrite each
    // other across the two-phase write.
    let mut claimed: BTreeMap<Uuid, Uuid> = BTreeMap::new();
    for source in &artifact.sources {
        let classified = if let Some(tile) = remote_by_id.get(&source.source_tile_id) {
            let action = if tile.source_state == 3 {
                PlanAction::Revive {
                    remote_revision: tile.revision,
                }
            } else if tile.title == source.write.source.title
                && tile.revision == source.write.source.revision
            {
                PlanAction::Unchanged
            } else {
                PlanAction::Update {
                    remote_revision: tile.revision,
                }
            };
            Classified {
                action,
                remote_id: Some(tile.source_tile_id),
                remote_plan_id: Some(tile.plan_id),
                via_external_id: false,
                matched_external_id: None,
            }
        } else {
            let mut matched = None;
            for key in external_id_candidates(source) {
                if let Some(tile) = remote_by_external_id.get(key.as_str()) {
                    matched = Some((key, tile));
                    break;
                }
            }
            match matched {
                Some((key, tile)) => Classified {
                    action: if tile.source_state == 3 {
                        PlanAction::Revive {
                            remote_revision: tile.revision,
                        }
                    } else {
                        PlanAction::Update {
                            remote_revision: tile.revision,
                        }
                    },
                    remote_id: Some(tile.source_tile_id),
                    remote_plan_id: Some(tile.plan_id),
                    via_external_id: true,
                    matched_external_id: Some(key),
                },
                None => Classified {
                    action: PlanAction::Create,
                    remote_id: None,
                    remote_plan_id: None,
                    via_external_id: false,
                    matched_external_id: None,
                },
            }
        };
        if let Some(remote_id) = classified.remote_id {
            if let Some(other) = claimed.insert(remote_id, source.source_tile_id) {
                bail!(
                    "artifact sources {other} and {} both match remote tile \
                     {remote_id}; refusing an ambiguous import",
                    source.source_tile_id
                );
            }
        }
        out.insert(source.source_tile_id, classified);
    }
    Ok(out)
}

async fn preview(ctx: &AppContext, path: &str, json: bool) -> Result<ExitCode> {
    let artifact = load_artifact(path)?;
    let problems = validate(&artifact);
    if !problems.is_empty() {
        for problem in &problems {
            crate::outln!("error: {problem}");
        }
        bail!(
            "artifact refused: {} validation problem(s); fix the export or the \
             artifact before importing",
            problems.len()
        );
    }

    // Remote diff: index live source tiles by id and external_id. CANCELLED
    // tiles still occupy both key spaces, so they classify as Revive.
    let remote = crate::app::list_source_tiles(ctx, None).await?;
    let classified = classify_sources(&artifact, &remote)?;

    let mut entries = Vec::with_capacity(artifact.sources.len());
    for source in &artifact.sources {
        let class = &classified[&source.source_tile_id];
        entries.push(PlanEntry {
            source_tile_id: source.source_tile_id,
            title: source.write.source.title.clone(),
            action: class.action.clone(),
            remote_id: class.remote_id,
            via_external_id: class.via_external_id,
        });
    }

    if json {
        let plan: Vec<Value> = entries
            .iter()
            .map(|e| {
                serde_json::json!({
                    "source_tile_id": e.source_tile_id,
                    "title": e.title,
                    "action": match &e.action {
                        PlanAction::Create => "create",
                        PlanAction::Unchanged => "unchanged",
                        PlanAction::Update { .. } => "update",
                        PlanAction::Revive { .. } => "revive",
                    },
                    "remote_revision": match &e.action {
                        PlanAction::Update { remote_revision }
                        | PlanAction::Revive { remote_revision } => Some(*remote_revision),
                        _ => None,
                    },
                    "remote_id": e.remote_id,
                    "matched_by": e
                        .via_external_id
                        .then_some("external_id")
                        .or(e.remote_id.map(|_| "source_tile_id")),
                })
            })
            .collect();
        crate::outln!("{}", serde_json::to_string_pretty(&plan)?);
    } else {
        for entry in &entries {
            let action = match &entry.action {
                PlanAction::Create => "create".to_string(),
                PlanAction::Unchanged => "unchanged".to_string(),
                PlanAction::Update { remote_revision } => {
                    format!("update (remote revision {remote_revision})")
                }
                PlanAction::Revive { remote_revision } => {
                    format!(
                        "update cancelled tile (remote revision {remote_revision}; \
                         stays cancelled — there is no revive command)"
                    )
                }
            };
            let matched = if entry.via_external_id {
                "  [external_id match]"
            } else {
                ""
            };
            let remote = entry
                .remote_id
                .map(|id| format!("  -> {id}"))
                .unwrap_or_default();
            crate::outln!(
                "{}  {}  {}{}{}",
                entry.source_tile_id,
                action,
                entry.title,
                matched,
                remote
            );
        }
        let creates = entries
            .iter()
            .filter(|e| e.action == PlanAction::Create)
            .count();
        let updates = entries
            .iter()
            .filter(|e| {
                matches!(
                    e.action,
                    PlanAction::Update { .. } | PlanAction::Revive { .. }
                )
            })
            .count();
        let unchanged = entries
            .iter()
            .filter(|e| e.action == PlanAction::Unchanged)
            .count();
        crate::outln!(
            "{} source(s): {creates} create, {updates} update/revive, {unchanged} unchanged",
            entries.len()
        );
    }
    Ok(ExitCode::SUCCESS)
}

fn load_artifact(path: &str) -> Result<Artifact> {
    let text = if path == "-" {
        let mut buf = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut buf)
            .context("could not read artifact from stdin")?;
        buf
    } else {
        fs::read_to_string(path).with_context(|| format!("could not read artifact `{path}`"))?
    };
    serde_json::from_str(&text).context("artifact is not valid JSON")
}

/// Fail-closed validation: returns every problem found; an empty vec means
/// the artifact is safe to plan against.
fn validate(artifact: &Artifact) -> Vec<String> {
    let mut problems = Vec::new();

    if artifact.schema_version != SUPPORTED_SCHEMA_VERSION {
        problems.push(format!(
            "unsupported schema_version {} (this CLI understands {SUPPORTED_SCHEMA_VERSION})",
            artifact.schema_version
        ));
    }
    if artifact.sources.is_empty() {
        problems.push("artifact contains no sources".to_string());
    }

    // Owner consistency: every write-shaped source must belong to the
    // artifact-level owner.
    for source in &artifact.sources {
        if source.write.source.owner_id != artifact.owner_id {
            problems.push(format!(
                "source {} owner_id {} does not match artifact owner_id {}",
                source.source_tile_id, source.write.source.owner_id, artifact.owner_id
            ));
        }
        if source.write.definition.is_none() {
            problems.push(format!(
                "source {} has no write-shaped `definition`; cannot plan an import",
                source.source_tile_id
            ));
        }
        // DemandDriven (generation_kind = 2) sources produce occurrences
        // only through flows; a missing flow set must refuse, not silently
        // import a dead source (core#410 acceptance).
        let demand_driven = source
            .raw
            .get("v1_source_tile")
            .into_iter()
            .flatten()
            .any(|row| row.get("generation_kind").and_then(Value::as_i64) == Some(2));
        if demand_driven
            && source
                .write
                .definition
                .as_ref()
                .is_some_and(|d| d.flows.is_empty())
        {
            problems.push(format!(
                "source {} is DemandDriven (generation_kind=2) but its write shape \
                 carries no flows; refusing rather than importing a source that \
                 can never produce occurrences",
                source.source_tile_id
            ));
        }
    }

    // Flow `target_plan_id` references (sequence steps / companions) carry
    // source-Core plan UUIDs. They can only be remapped when the target
    // plan belongs to a source inside this artifact; anything else would
    // dangle silently until the flow tick touches it.
    let artifact_plans: BTreeSet<Uuid> = artifact
        .sources
        .iter()
        .map(|s| s.write.source.plan_id)
        .collect();
    for source in &artifact.sources {
        let Some(definition) = &source.write.definition else {
            continue;
        };
        let mut foreign = BTreeSet::new();
        let mut targets = BTreeSet::new();
        for flow in &definition.flows {
            find_target_plan_ids(flow, &mut targets);
        }
        for target in targets {
            if !artifact_plans.contains(&target) {
                foreign.insert(target);
            }
        }
        for target in foreign {
            problems.push(format!(
                "source {} flow references plan_id {target} outside the artifact; \
                 cannot remap it onto a created plan",
                source.source_tile_id
            ));
        }
    }

    // Escape-section scan: unrepresentable semantics anywhere in the
    // owner-scoped normalized rows refuse the whole artifact.
    let mut escape: Vec<(&str, &BTreeMap<String, Vec<Value>>)> = vec![
        ("flows", &artifact.flows),
        ("conditions", &artifact.conditions),
        ("relations", &artifact.relations),
        ("windows", &artifact.windows),
    ];
    for source in &artifact.sources {
        escape.push(("source.raw", &source.raw));
    }
    let mut seen_tables = BTreeSet::new();
    for (section, tables) in escape {
        for (table, rows) in tables {
            if rows.is_empty() {
                continue;
            }
            if UNREPRESENTABLE_TABLES.contains(&table.as_str()) {
                problems.push(format!(
                    "{section}: table `{table}` holds {} row(s) of semantics the \
                     write shape cannot express (targeted signals / companion \
                     proposals); refusing silent drop",
                    rows.len()
                ));
                continue;
            }
            for row in rows {
                let Some(obj) = row.as_object() else { continue };
                for key in UNREPRESENTABLE_COLUMNS {
                    if obj.get(*key).is_some_and(|v| !v.is_null()) {
                        let tag = format!("{section}.{table}");
                        if seen_tables.insert((tag.clone(), (*key).to_string())) {
                            problems.push(format!(
                                "{tag}: column `{key}` is set — semantics outside \
                                 the write shape (inside scope / pick-at reference \
                                 internals / baseline inside-window ref)"
                            ));
                        }
                    }
                }
            }
        }
    }

    problems
}

// ---------------------------------------------------------------------------
// Apply.
// ---------------------------------------------------------------------------

/// Recursively collect every `target_plan_id` UUID inside a flow JSON value.
fn find_target_plan_ids(value: &Value, out: &mut BTreeSet<Uuid>) {
    match value {
        Value::Object(map) => {
            for (key, inner) in map {
                if key == "target_plan_id" {
                    if let Some(id) = inner.as_str().and_then(|s| Uuid::parse_str(s).ok()) {
                        out.insert(id);
                    }
                } else {
                    find_target_plan_ids(inner, out);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                find_target_plan_ids(item, out);
            }
        }
        _ => {}
    }
}

/// Deep-copy `value`, rewriting every `target_plan_id` UUID found in
/// `plan_map`. Unmapped ids are left untouched (preflight guarantees they
/// cannot exist).
fn remap_value(value: &Value, plan_map: &BTreeMap<Uuid, Uuid>) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = serde_json::Map::with_capacity(map.len());
            for (key, inner) in map {
                if key == "target_plan_id" {
                    if let Some(id) = inner.as_str().and_then(|s| Uuid::parse_str(s).ok()) {
                        if let Some(new_id) = plan_map.get(&id) {
                            out.insert(key.clone(), Value::String(new_id.to_string()));
                            continue;
                        }
                    }
                }
                out.insert(key.clone(), remap_value(inner, plan_map));
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| remap_value(item, plan_map))
                .collect(),
        ),
        _ => value.clone(),
    }
}

/// Rewrite one relation endpoint reference. `existing` refs into artifact
/// sources become `local` refs bound to that source's fresh
/// `source_client_local_id`; refs to sources already present on the target
/// owner stay `existing`; anything else is an unmapped external reference
/// and refuses the apply.
fn rewrite_endpoint_ref(
    reference: &Value,
    clid_of: &BTreeMap<Uuid, Uuid>,
    remote_ids: &BTreeSet<Uuid>,
    relation_label: &str,
) -> Result<Value> {
    let kind = reference.get("kind").and_then(Value::as_str).unwrap_or("");
    match kind {
        "local" => Ok(reference.clone()),
        "existing" => {
            let id = reference
                .get("source_tile_id")
                .and_then(Value::as_str)
                .and_then(|s| Uuid::parse_str(s).ok())
                .ok_or_else(|| {
                    anyhow!("relation `{relation_label}` has an `existing` ref without a valid source_tile_id")
                })?;
            if let Some(clid) = clid_of.get(&id) {
                Ok(serde_json::json!({"kind": "local", "client_local_id": clid}))
            } else if remote_ids.contains(&id) {
                Ok(reference.clone())
            } else {
                bail!(
                    "relation `{relation_label}` references source_tile_id {id} that is \
                     neither in the artifact nor on the target owner; refusing to \
                     leave a dangling reference"
                )
            }
        }
        other => bail!("relation `{relation_label}` has unknown endpoint kind `{other}`"),
    }
}

/// Rewrite a source's `definition.relations` payloads for the write path:
/// the subject ref always becomes `local` bound to this source's fresh
/// client-local id, and every `existing` ref is remapped or verified.
fn rewrite_relations(
    relations: &[Value],
    self_clid: Uuid,
    clid_of: &BTreeMap<Uuid, Uuid>,
    remote_ids: &BTreeSet<Uuid>,
) -> Result<Vec<Value>> {
    let mut out = Vec::with_capacity(relations.len());
    for (index, relation) in relations.iter().enumerate() {
        let label = relation
            .get("client_local_id")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| format!("#{index}"));
        let mut rewritten = relation.clone();
        let obj = rewritten
            .as_object_mut()
            .ok_or_else(|| anyhow!("relation `{label}` is not an object"))?;

        // subject_source_ref must be `local` bound to the payload's
        // source_client_local_id (v1/14 §17-2 contract).
        obj.insert(
            "subject_source_ref".to_string(),
            serde_json::json!({"kind": "local", "client_local_id": self_clid}),
        );

        if let Some(reference) = obj.get("referenced_source_ref").cloned() {
            let fixed = rewrite_endpoint_ref(&reference, clid_of, remote_ids, &label)?;
            obj.insert("referenced_source_ref".to_string(), fixed);
        }
        if let Some(duration) = obj.get("duration_expression").cloned() {
            if let Some(inner) = duration.get("referenced_source_ref").cloned() {
                let fixed = rewrite_endpoint_ref(&inner, clid_of, remote_ids, &label)?;
                let mut duration = duration;
                if let Some(dobj) = duration.as_object_mut() {
                    dobj.insert("referenced_source_ref".to_string(), fixed);
                }
                obj.insert("duration_expression".to_string(), duration);
            }
        }
        out.push(rewritten);
    }
    Ok(out)
}

/// Convert the read-shaped `SourceScheduleDefinition` into the write-shaped
/// `CreateSourceScheduleDefinition`. Both serialize the same field names, so
/// a JSON round-trip is the canonical conversion (same trick the update
/// merge path uses).
fn to_create_schedule(
    schedule: &SourceScheduleDefinition,
) -> Result<CreateSourceScheduleDefinition> {
    let value = serde_json::to_value(schedule).context("serialize source schedule")?;
    serde_json::from_value(value).context("convert source schedule to write shape")
}

/// `external_id` override for an update payload. `None` keeps the
/// artifact's write shape verbatim (same-owner round-trip); `Some` is
/// used for external_id-matched tiles so the matching key survives the
/// rewrite — the artifact's own value when present, else the key that
/// matched.
fn update_external_id(source: &SourceExport, class: &Classified) -> Option<String> {
    if !class.via_external_id {
        return None;
    }
    Some(
        source
            .write
            .source
            .external_id
            .clone()
            .or_else(|| class.matched_external_id.clone())
            .expect("external_id-matched class always carries a key"),
    )
}

/// Shared payload fields for create/update — identical on the wire.
struct WritePayload {
    tile: tastile_api::source_tiles::ScheduleTileDefinition,
    plan: tastile_api::source_tiles::SchedulePlanDefinition,
    flows: Vec<Value>,
    schedule: CreateSourceScheduleDefinition,
    horizon: Span,
    relations: Vec<Value>,
    source_client_local_id: Uuid,
}

/// Build the full-replacement write payload for one artifact source.
/// `plan_map` remaps old artifact plan UUIDs onto effective plan UUIDs;
/// ids not yet known (sources still being created) must be absent from the
/// map and are fixed by the phase-B pass.
fn build_write_payload(
    source: &SourceExport,
    clid_of: &BTreeMap<Uuid, Uuid>,
    plan_map: &BTreeMap<Uuid, Uuid>,
    remote_ids: &BTreeSet<Uuid>,
    horizon: &Span,
    external_id: Option<String>,
) -> Result<WritePayload> {
    let self_clid = *clid_of.get(&source.source_tile_id).ok_or_else(|| {
        anyhow!(
            "source {} has no assigned client_local_id",
            source.source_tile_id
        )
    })?;
    let definition = source.write.definition.as_ref().ok_or_else(|| {
        anyhow!(
            "source {} lacks write-shaped definition",
            source.source_tile_id
        )
    })?;
    let flows: Vec<Value> = definition
        .flows
        .iter()
        .map(|flow| remap_value(flow, plan_map))
        .collect();
    let relations = rewrite_relations(&definition.relations, self_clid, clid_of, remote_ids)?;
    let mut tile = definition.tile.clone();
    if let Some(ext) = external_id {
        tile.external_id = Some(ext);
    }
    Ok(WritePayload {
        tile,
        plan: definition.plan.clone(),
        flows,
        schedule: to_create_schedule(&source.write.source.schedule)?,
        horizon: horizon.clone(),
        relations,
        source_client_local_id: self_clid,
    })
}

fn resolve_horizon(
    horizon_days: i64,
    horizon_start: Option<&str>,
    horizon_end: Option<&str>,
) -> Result<Span> {
    if let (Some(start), Some(end)) = (horizon_start, horizon_end) {
        let start = DateTime::parse_from_rfc3339(start)
            .with_context(|| format!("invalid --horizon-start `{start}`"))?
            .with_timezone(&Utc);
        let end = DateTime::parse_from_rfc3339(end)
            .with_context(|| format!("invalid --horizon-end `{end}`"))?
            .with_timezone(&Utc);
        if end <= start {
            bail!("--horizon-end must be after --horizon-start");
        }
        return Ok(Span { start, end });
    }
    if horizon_days <= 0 {
        bail!("--horizon-days must be positive");
    }
    let start = Utc::now();
    Ok(Span {
        start,
        end: start + chrono::Duration::days(horizon_days),
    })
}

/// Outcome of one source's apply, for reporting.
struct ApplyOutcome {
    source_tile_id: Uuid,
    title: String,
    action: &'static str,
    detail: String,
}

async fn apply(
    ctx: &AppContext,
    path: &str,
    horizon_days: i64,
    horizon_start: Option<&str>,
    horizon_end: Option<&str>,
    dry_run: bool,
    json: bool,
) -> Result<ExitCode> {
    let artifact = load_artifact(path)?;
    let problems = validate(&artifact);
    if !problems.is_empty() {
        for problem in &problems {
            crate::outln!("error: {problem}");
        }
        bail!("artifact refused: {} validation problem(s)", problems.len());
    }
    let horizon = resolve_horizon(horizon_days, horizon_start, horizon_end)?;

    // Remote state: classify every artifact source (by id, then by
    // external_id) and index live ids for relation endpoint verification.
    let remote = crate::app::list_source_tiles(ctx, None).await?;
    let remote_ids: BTreeSet<Uuid> = remote.iter().map(|t| t.source_tile_id).collect();
    let classified = classify_sources(&artifact, &remote)?;
    let target_owner = target_owner_id(ctx, &remote);

    // Fresh client-local ids bind `local` relation refs and the payload's
    // source_client_local_id within this apply run.
    let clid_of: BTreeMap<Uuid, Uuid> = artifact
        .sources
        .iter()
        .map(|s| (s.source_tile_id, Uuid::new_v4()))
        .collect();

    let is_update = |source: &SourceExport| {
        matches!(
            classified[&source.source_tile_id].action,
            PlanAction::Update { .. } | PlanAction::Revive { .. }
        )
    };

    // Preflight: build every payload once so relation/external-ref errors
    // surface before the first write. For Create sources the plan map is
    // incomplete by definition; their flows are sent verbatim and fixed in
    // phase B, so payloads are rebuilt there anyway.
    let mut preflight_plan_map: BTreeMap<Uuid, Uuid> = BTreeMap::new();
    for source in &artifact.sources {
        let class = &classified[&source.source_tile_id];
        if is_update(source) {
            if let Some(remote_plan) = class.remote_plan_id {
                preflight_plan_map.insert(source.write.source.plan_id, remote_plan);
            }
        }
    }
    for source in &artifact.sources {
        if is_update(source) {
            build_write_payload(
                source,
                &clid_of,
                &preflight_plan_map,
                &remote_ids,
                &horizon,
                update_external_id(source, &classified[&source.source_tile_id]),
            )
            .with_context(|| format!("source {} payload failed", source.source_tile_id))?;
        } else {
            // Create payloads still need relation rewriting validated; flows
            // pass through verbatim (targets remapped in phase B).
            let self_clid = clid_of[&source.source_tile_id];
            let definition = source.write.definition.as_ref().unwrap();
            rewrite_relations(&definition.relations, self_clid, &clid_of, &remote_ids)
                .with_context(|| format!("source {} relations failed", source.source_tile_id))?;
        }
    }

    let mut outcomes: Vec<ApplyOutcome> = Vec::new();

    if dry_run {
        for source in &artifact.sources {
            let class = &classified[&source.source_tile_id];
            let (action, detail) = match &class.action {
                PlanAction::Create => ("create", String::new()),
                PlanAction::Unchanged => ("unchanged", String::new()),
                PlanAction::Update { remote_revision } | PlanAction::Revive { remote_revision } => {
                    ("update", format!("remote revision {remote_revision}"))
                }
            };
            outcomes.push(ApplyOutcome {
                source_tile_id: source.source_tile_id,
                title: source.write.source.title.clone(),
                action,
                detail,
            });
        }
    } else {
        let _permit = crate::app::guard_write(ctx).await?;
        let token = ctx.require_token()?.clone();
        let target_owner = target_owner.ok_or_else(|| {
            anyhow!(
                "cannot determine the target owner for idempotent import keys; \
                 the credential carries no owner and the remote owner has no tiles"
            )
        })?;

        // `created`: artifact source_tile_id -> (new remote source_tile_id,
        // new plan_id, post-create revision).
        let mut created: BTreeMap<Uuid, (Uuid, Uuid, i64)> = BTreeMap::new();
        // `post_revision`: remote source_tile_id -> revision after phase A,
        // needed as expected_revision for phase-B PUTs.
        let mut post_revision: BTreeMap<Uuid, i64> = BTreeMap::new();

        // Phase A1: updates. Their effective plan ids are already known
        // (the remote tile's own plan), so flows remap completely here.
        for source in &artifact.sources {
            let class = &classified[&source.source_tile_id];
            let (PlanAction::Update { remote_revision } | PlanAction::Revive { remote_revision }) =
                &class.action
            else {
                continue;
            };
            let remote_revision = *remote_revision;
            let remote_id = class.remote_id.expect("update class has remote_id");
            let payload = build_write_payload(
                source,
                &clid_of,
                &preflight_plan_map,
                &remote_ids,
                &horizon,
                update_external_id(source, class),
            )?;
            let mut req =
                tastile_api::source_tiles::UpdateSourceTileRequest::new(UpdateSourceTilePayload {
                    tile: payload.tile,
                    plan: payload.plan,
                    flows: payload.flows,
                    schedule: payload.schedule,
                    horizon: payload.horizon,
                    relations: Some(payload.relations),
                    source_client_local_id: Some(payload.source_client_local_id),
                })
                .with_expected_revision(remote_revision);
            req.idempotency_key = import_idempotency_key(
                target_owner,
                artifact.owner_id,
                remote_id,
                &format!("update:{remote_revision}"),
            );
            let response =
                tastile_api::source_tiles::update_source_tile(ctx, &token, remote_id, &req)
                    .await
                    .with_context(|| format!("update {remote_id} failed"))?;
            if let Some(rev) = response.revision {
                post_revision.insert(remote_id, rev);
            }
            outcomes.push(ApplyOutcome {
                source_tile_id: source.source_tile_id,
                title: source.write.source.title.clone(),
                action: "update",
                detail: format!("as {remote_id}"),
            });
        }

        // Phase A2: creates. Flows go verbatim (target_plan_id has no FK);
        // phase B rewrites them once every new plan id is known. The
        // stamped/preserved external_id gives later runs a stable match.
        for source in &artifact.sources {
            if classified[&source.source_tile_id].action != PlanAction::Create {
                continue;
            }
            let definition = source.write.definition.as_ref().unwrap();
            let self_clid = clid_of[&source.source_tile_id];
            let relations =
                rewrite_relations(&definition.relations, self_clid, &clid_of, &remote_ids)?;
            let mut tile = definition.tile.clone();
            tile.external_id = Some(
                source
                    .write
                    .source
                    .external_id
                    .clone()
                    .unwrap_or_else(|| stamped_external_id(source.source_tile_id)),
            );
            let payload = CreateSourceTilePayload {
                tile,
                plan: definition.plan.clone(),
                flows: definition.flows.clone(),
                schedule: to_create_schedule(&source.write.source.schedule)?,
                horizon: horizon.clone(),
                relations: Some(relations),
                source_client_local_id: Some(self_clid),
            };
            let mut req = CreateSourceTileRequest::new(payload);
            req.idempotency_key = import_idempotency_key(
                target_owner,
                artifact.owner_id,
                source.source_tile_id,
                "create",
            );
            let response: CommandResponse =
                tastile_api::source_tiles::create_source_tile(ctx, &token, &req)
                    .await
                    .with_context(|| format!("create {} failed", source.source_tile_id))?;
            let meta = response.aggregate_meta.as_ref().ok_or_else(|| {
                anyhow!(
                    "create {} succeeded but aggregate_meta is missing; \
                     cannot bind the new source for flow remap",
                    source.source_tile_id
                )
            })?;
            let new_source_id = meta
                .get("source_tile_id")
                .and_then(Value::as_str)
                .and_then(|s| Uuid::parse_str(s).ok())
                .ok_or_else(|| anyhow!("aggregate_meta.source_tile_id missing or invalid"))?;
            let new_plan_id = meta
                .get("plan_id")
                .and_then(Value::as_str)
                .and_then(|s| Uuid::parse_str(s).ok())
                .ok_or_else(|| anyhow!("aggregate_meta.plan_id missing or invalid"))?;
            let revision = response.revision.ok_or_else(|| {
                anyhow!(
                    "create {} response carried no revision",
                    source.source_tile_id
                )
            })?;
            created.insert(
                source.source_tile_id,
                (new_source_id, new_plan_id, revision),
            );
            post_revision.insert(new_source_id, revision);
            outcomes.push(ApplyOutcome {
                source_tile_id: source.source_tile_id,
                title: source.write.source.title.clone(),
                action: "create",
                detail: format!("as {new_source_id}"),
            });
        }

        // Phase B: complete the plan map and PUT the final payload for
        // every created source, plus every updated source whose flows
        // referenced a plan that was just created.
        if !created.is_empty() {
            let created_plan_ids: BTreeSet<Uuid> = artifact
                .sources
                .iter()
                .filter(|s| created.contains_key(&s.source_tile_id))
                .map(|s| s.write.source.plan_id)
                .collect();
            let mut full_plan_map = preflight_plan_map.clone();
            for source in &artifact.sources {
                if let Some((_, new_plan_id, _)) = created.get(&source.source_tile_id) {
                    full_plan_map.insert(source.write.source.plan_id, *new_plan_id);
                }
            }

            let mut phase_b: Vec<(Uuid /*remote id*/, &SourceExport)> = Vec::new();
            for source in &artifact.sources {
                if let Some((new_id, _, _)) = created.get(&source.source_tile_id) {
                    // Phase B exists only to remap `target_plan_id`; a
                    // created source whose flows carry none skips the
                    // extra revision bump.
                    let definition = source.write.definition.as_ref().unwrap();
                    let mut targets = BTreeSet::new();
                    for flow in &definition.flows {
                        find_target_plan_ids(flow, &mut targets);
                    }
                    if !targets.is_empty() {
                        phase_b.push((*new_id, source));
                    }
                    continue;
                }
                // Update-kind sources only need phase B when a flow target
                // points at a just-created plan.
                if is_update(source) {
                    let definition = source.write.definition.as_ref().unwrap();
                    let mut targets = BTreeSet::new();
                    for flow in &definition.flows {
                        find_target_plan_ids(flow, &mut targets);
                    }
                    // targets are plan ids; a hit means the flow references a
                    // created source's plan (artifact plan ids are unique per
                    // source in practice; collisions would already be broken).
                    let needs = targets.iter().any(|t| created_plan_ids.contains(t));
                    if needs {
                        phase_b.push((
                            classified[&source.source_tile_id]
                                .remote_id
                                .expect("update class has remote_id"),
                            source,
                        ));
                    }
                }
            }

            for (remote_id, source) in phase_b {
                let class = &classified[&source.source_tile_id];
                // Created sources must re-write the external_id stamped at
                // create time or the phase-B PUT would clear the match key.
                let external_id = if created.contains_key(&source.source_tile_id) {
                    Some(
                        source
                            .write
                            .source
                            .external_id
                            .clone()
                            .unwrap_or_else(|| stamped_external_id(source.source_tile_id)),
                    )
                } else {
                    update_external_id(source, class)
                };
                let payload = build_write_payload(
                    source,
                    &clid_of,
                    &full_plan_map,
                    &remote_ids,
                    &horizon,
                    external_id,
                )?;
                let revision = *post_revision
                    .get(&remote_id)
                    .ok_or_else(|| anyhow!("no post-phase-A revision for {remote_id}"))?;
                let mut req = tastile_api::source_tiles::UpdateSourceTileRequest::new(
                    UpdateSourceTilePayload {
                        tile: payload.tile,
                        plan: payload.plan,
                        flows: payload.flows,
                        schedule: payload.schedule,
                        horizon: payload.horizon,
                        relations: Some(payload.relations),
                        source_client_local_id: Some(payload.source_client_local_id),
                    },
                )
                .with_expected_revision(revision);
                req.idempotency_key = import_idempotency_key(
                    target_owner,
                    artifact.owner_id,
                    remote_id,
                    &format!("update:{revision}"),
                );
                tastile_api::source_tiles::update_source_tile(ctx, &token, remote_id, &req)
                    .await
                    .with_context(|| format!("phase-B remap PUT {remote_id} failed"))?;
            }
        }
    }

    // Reporting.
    if json {
        let plan: Vec<Value> = outcomes
            .iter()
            .map(|o| {
                serde_json::json!({
                    "source_tile_id": o.source_tile_id,
                    "title": o.title,
                    "action": o.action,
                    "detail": o.detail,
                })
            })
            .collect();
        crate::outln!("{}", serde_json::to_string_pretty(&plan)?);
    } else {
        for outcome in &outcomes {
            crate::outln!(
                "{}  {}  {}{}",
                outcome.source_tile_id,
                outcome.action,
                outcome.title,
                if outcome.detail.is_empty() {
                    String::new()
                } else {
                    format!("  ({})", outcome.detail)
                }
            );
        }
        crate::outln!("{} source(s) processed", outcomes.len());
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const OWNER: &str = "019a0000-0000-7000-8000-000000000001";
    const SOURCE: &str = "019a0000-0000-7000-8000-0000000000a1";
    const PLAN: &str = "019a0000-0000-7000-8000-0000000000b1";

    /// Minimal valid artifact: one ACTIVE one-time source with a write
    /// shape and empty escape sections.
    fn artifact_json() -> Value {
        json!({
            "schema_version": 1,
            "generated_at": "2026-12-02T00:00:00Z",
            "owner_id": OWNER,
            "sources": [{
                "source_tile_id": SOURCE,
                "plan_id": PLAN,
                "write": {
                    "source": {
                        "source_tile_id": SOURCE,
                        "plan_id": PLAN,
                        "owner_id": OWNER,
                        "revision": 3,
                        "source_state": 0,
                        "title": "Daily study",
                        "plan_role": 0,
                        "schedule": {
                            "required_duration_ms": 1800000,
                            "generation": {"kind": 1, "interval_ms": 86400000},
                            "window": {"start_offset_ms": 0, "end_offset_ms": 14400000},
                            "split_policy": {"kind": 0},
                            "priority": 0
                        },
                        "created_at": "2026-12-01T00:00:00Z",
                        "updated_at": "2026-12-01T00:00:00Z"
                    },
                    "definition": {
                        "tile": {"title": "Daily study"},
                        "plan": {
                            "role": 0,
                            "completion": null,
                            "planning": null,
                            "metrics": [],
                            "decisions": [],
                            "references": []
                        },
                        "flows": [],
                        "relations": [],
                        "source_client_local_id": null
                    },
                    "relations": []
                },
                "raw": {
                    "v1_source_tile": [{
                        "source_tile_id": SOURCE,
                        "plan_id": PLAN,
                        "generation_kind": 1
                    }]
                }
            }],
            "flows": {},
            "conditions": {},
            "relations": {},
            "windows": {},
            "runtime_snapshot": {}
        })
    }

    fn parse(value: Value) -> Artifact {
        serde_json::from_value(value).expect("test artifact must deserialize")
    }

    #[test]
    fn valid_artifact_passes_validation() {
        let artifact = parse(artifact_json());
        assert!(validate(&artifact).is_empty());
    }

    #[test]
    fn rejects_wrong_schema_version() {
        let mut value = artifact_json();
        value["schema_version"] = json!(99);
        let problems = validate(&parse(value));
        assert!(problems.iter().any(|p| p.contains("schema_version")));
    }

    #[test]
    fn rejects_owner_mismatch() {
        let mut value = artifact_json();
        value["sources"][0]["write"]["source"]["owner_id"] =
            json!("019a0000-0000-7000-8000-0000000000ff");
        let problems = validate(&parse(value));
        assert!(problems.iter().any(|p| p.contains("owner_id")));
    }

    #[test]
    fn refuses_demand_driven_source_without_flows() {
        let mut value = artifact_json();
        value["sources"][0]["raw"]["v1_source_tile"][0]["generation_kind"] = json!(2);
        let problems = validate(&parse(value));
        assert!(
            problems
                .iter()
                .any(|p| p.contains("DemandDriven") && p.contains("no flows"))
        );
    }

    #[test]
    fn demand_driven_with_flows_is_allowed() {
        let mut value = artifact_json();
        value["sources"][0]["raw"]["v1_source_tile"][0]["generation_kind"] = json!(2);
        value["sources"][0]["write"]["definition"]["flows"] = json!([{"flow_id": "x"}]);
        let problems = validate(&parse(value));
        assert!(!problems.iter().any(|p| p.contains("DemandDriven")));
    }

    #[test]
    fn refuses_unrepresentable_escape_table() {
        let mut value = artifact_json();
        value["flows"]["v1_flow_signal"] = json!([{"id": "s1", "kind": 0}]);
        let problems = validate(&parse(value));
        assert!(problems.iter().any(|p| p.contains("v1_flow_signal")));
    }

    #[test]
    fn refuses_unrepresentable_column_value() {
        let mut value = artifact_json();
        value["conditions"]["v1_condition"] = json!([{"id": "c1", "baseline_inside_window_ref_id": "019a0000-0000-7000-8000-0000000000c1"}]);
        let problems = validate(&parse(value));
        assert!(
            problems
                .iter()
                .any(|p| p.contains("baseline_inside_window_ref_id"))
        );
    }

    #[test]
    fn null_unrepresentable_columns_are_tolerated() {
        let mut value = artifact_json();
        value["conditions"]["v1_condition"] =
            json!([{"id": "c1", "baseline_inside_window_ref_id": null}]);
        let problems = validate(&parse(value));
        assert!(
            !problems
                .iter()
                .any(|p| p.contains("baseline_inside_window_ref_id"))
        );
    }

    #[test]
    fn foreign_flow_target_plan_id_is_rejected() {
        let mut value = artifact_json();
        value["sources"][0]["write"]["definition"]["flows"] = json!([{
            "observes": [],
            "candidates": [{
                "when": null,
                "rank": 0,
                "outputs": [{
                    "propose_new_plan_placement_sequence": {
                        "proposal": {"span": {"start": "2026-01-01T00:00:00Z", "end": "2026-01-01T01:00:00Z"}},
                        "sequence_steps": [{
                            "wait_before_ms": 0,
                            "emit_duration_ms": 60000,
                            "target_plan_id": "019a0000-0000-7000-8000-00000000dead"
                        }]
                    }
                }]
            }]
        }]);
        let problems = validate(&parse(value));
        assert!(problems.iter().any(|p| p.contains("outside the artifact")));
    }

    #[test]
    fn intra_artifact_flow_target_plan_id_is_allowed() {
        let mut value = artifact_json();
        // Second source whose plan the first source's flow targets.
        let mut second = value["sources"][0].clone();
        second["source_tile_id"] = json!("019a0000-0000-7000-8000-0000000000a2");
        second["write"]["source"]["source_tile_id"] = json!("019a0000-0000-7000-8000-0000000000a2");
        second["write"]["source"]["plan_id"] = json!("019a0000-0000-7000-8000-0000000000b2");
        second["raw"]["v1_source_tile"][0]["source_tile_id"] =
            json!("019a0000-0000-7000-8000-0000000000a2");
        second["raw"]["v1_source_tile"][0]["plan_id"] =
            json!("019a0000-0000-7000-8000-0000000000b2");
        value["sources"].as_array_mut().unwrap().push(second);
        value["sources"][0]["write"]["definition"]["flows"] = json!([{
            "candidates": [{
                "outputs": [{
                    "propose_new_plan_placement_sequence": {
                        "sequence_steps": [{
                            "wait_before_ms": 0,
                            "emit_duration_ms": 60000,
                            "target_plan_id": "019a0000-0000-7000-8000-0000000000b2"
                        }]
                    }
                }]
            }]
        }]);
        let problems = validate(&parse(value));
        assert!(!problems.iter().any(|p| p.contains("outside the artifact")));
    }

    #[test]
    fn remap_value_rewrites_nested_target_plan_id() {
        let old = Uuid::parse_str("019a0000-0000-7000-8000-0000000000b1").unwrap();
        let new = Uuid::parse_str("019a0000-0000-7000-8000-0000000000c1").unwrap();
        let mut map = BTreeMap::new();
        map.insert(old, new);
        let flow = json!({
            "candidates": [{
                "outputs": [{
                    "sequence_steps": [{"target_plan_id": old.to_string(), "wait_before_ms": 0}]
                }]
            }]
        });
        let remapped = remap_value(&flow, &map);
        assert_eq!(
            remapped["candidates"][0]["outputs"][0]["sequence_steps"][0]["target_plan_id"],
            json!(new.to_string())
        );
    }

    #[test]
    fn rewrite_relations_binds_subject_and_remaps_existing() {
        let self_id = Uuid::new_v4();
        let other_artifact = Uuid::new_v4();
        let other_clid = Uuid::new_v4();
        let mut clid_of = BTreeMap::new();
        clid_of.insert(self_id, Uuid::new_v4());
        clid_of.insert(other_artifact, other_clid);
        let remote_ids = BTreeSet::new();
        let relations = vec![json!({
            "client_local_id": Uuid::new_v4().to_string(),
            "subject_source_ref": {"kind": "existing", "source_tile_id": self_id.to_string()},
            "referenced_source_ref": {"kind": "existing", "source_tile_id": other_artifact.to_string()},
            "duration_expression": {"kind": "reference_span", "referenced_source_ref": {"kind": "existing", "source_tile_id": other_artifact.to_string()}}
        })];
        let out = rewrite_relations(&relations, clid_of[&self_id], &clid_of, &remote_ids).unwrap();
        assert_eq!(
            out[0]["subject_source_ref"],
            json!({"kind": "local", "client_local_id": clid_of[&self_id].to_string()})
        );
        assert_eq!(
            out[0]["referenced_source_ref"],
            json!({"kind": "local", "client_local_id": other_clid.to_string()})
        );
        assert_eq!(
            out[0]["duration_expression"]["referenced_source_ref"],
            json!({"kind": "local", "client_local_id": other_clid.to_string()})
        );
    }

    #[test]
    fn rewrite_relations_refuses_external_ref() {
        let self_id = Uuid::new_v4();
        let mut clid_of = BTreeMap::new();
        clid_of.insert(self_id, Uuid::new_v4());
        let remote_ids = BTreeSet::new();
        let foreign = Uuid::new_v4();
        let relations = vec![json!({
            "subject_source_ref": {"kind": "existing", "source_tile_id": self_id.to_string()},
            "referenced_source_ref": {"kind": "existing", "source_tile_id": foreign.to_string()}
        })];
        let err =
            rewrite_relations(&relations, clid_of[&self_id], &clid_of, &remote_ids).unwrap_err();
        assert!(
            err.to_string()
                .contains("neither in the artifact nor on the target owner")
        );
    }

    // -- apply identity (external_id matching + idempotency keys) ---------

    /// Build a `SourceTileRead` by mutating the minimal artifact's
    /// `write.source` JSON — it already carries every required field.
    fn remote_tile(
        source_tile_id: Uuid,
        external_id: Option<&str>,
        source_state: i32,
        revision: i64,
        title: &str,
    ) -> SourceTileRead {
        let mut value = artifact_json();
        let source = &mut value["sources"][0]["write"]["source"];
        source["source_tile_id"] = json!(source_tile_id.to_string());
        source["plan_id"] = json!(Uuid::new_v4().to_string());
        source["external_id"] = external_id.map_or(Value::Null, |e| json!(e));
        source["source_state"] = json!(source_state);
        source["revision"] = json!(revision);
        source["title"] = json!(title);
        serde_json::from_value(source.clone()).expect("remote tile")
    }

    fn source_id() -> Uuid {
        Uuid::parse_str(SOURCE).unwrap()
    }

    #[test]
    fn classify_create_without_remote_match() {
        let artifact = parse(artifact_json());
        let classified = classify_sources(&artifact, &[]).unwrap();
        let class = &classified[&source_id()];
        assert_eq!(class.action, PlanAction::Create);
        assert_eq!(class.remote_id, None);
    }

    #[test]
    fn classify_unchanged_and_update_by_source_tile_id() {
        let artifact = parse(artifact_json());
        let write = &artifact.sources[0].write.source;
        let same = remote_tile(source_id(), None, 0, write.revision, &write.title);
        let classified = classify_sources(&artifact, &[same]).unwrap();
        assert_eq!(classified[&source_id()].action, PlanAction::Unchanged);

        let moved = remote_tile(source_id(), None, 0, write.revision + 5, "other title");
        let classified = classify_sources(&artifact, &[moved]).unwrap();
        let class = &classified[&source_id()];
        assert!(matches!(class.action, PlanAction::Update { .. }));
        assert_eq!(class.remote_id, Some(source_id()));
        assert!(!class.via_external_id);
    }

    #[test]
    fn classify_update_by_stamped_external_id() {
        let mut value = artifact_json();
        value["sources"][0]["write"]["source"]["external_id"] = Value::Null;
        let artifact = parse(value);
        let remote_id = Uuid::new_v4();
        let stamped = stamped_external_id(source_id());
        let remote = remote_tile(remote_id, Some(&stamped), 0, 3, "imported title");
        let classified = classify_sources(&artifact, &[remote]).unwrap();
        let class = &classified[&source_id()];
        assert!(matches!(class.action, PlanAction::Update { .. }));
        assert_eq!(class.remote_id, Some(remote_id));
        assert!(class.via_external_id);
        assert_eq!(class.matched_external_id.as_deref(), Some(stamped.as_str()));
    }

    #[test]
    fn classify_prefers_artifact_external_id_over_stamped() {
        let mut value = artifact_json();
        value["sources"][0]["write"]["source"]["external_id"] = json!("muse-42");
        let artifact = parse(value);
        let remote_id = Uuid::new_v4();
        let remote = remote_tile(remote_id, Some("muse-42"), 0, 1, "t");
        let classified = classify_sources(&artifact, &[remote]).unwrap();
        let class = &classified[&source_id()];
        assert_eq!(class.matched_external_id.as_deref(), Some("muse-42"));
    }

    #[test]
    fn classify_cancelled_remote_is_revive_update() {
        let artifact = parse(artifact_json());
        let write = &artifact.sources[0].write.source;
        let remote = remote_tile(source_id(), None, 3, write.revision, &write.title);
        let classified = classify_sources(&artifact, &[remote]).unwrap();
        assert!(matches!(
            classified[&source_id()].action,
            PlanAction::Revive { .. }
        ));
    }

    #[test]
    fn classify_rejects_two_sources_claiming_one_remote() {
        let mut value = artifact_json();
        let mut second = value["sources"][0].clone();
        second["source_tile_id"] = json!("019a0000-0000-7000-8000-0000000000a2");
        second["write"]["source"]["source_tile_id"] = json!("019a0000-0000-7000-8000-0000000000a2");
        // Both sources carry the same external_id → both match one remote.
        second["write"]["source"]["external_id"] = json!("dup-ext");
        value["sources"][0]["write"]["source"]["external_id"] = json!("dup-ext");
        value["sources"].as_array_mut().unwrap().push(second);
        let artifact = parse(value);
        let remote_id = Uuid::new_v4();
        let remote = remote_tile(remote_id, Some("dup-ext"), 0, 1, "t");
        assert!(classify_sources(&artifact, &[remote]).is_err());
    }

    #[test]
    fn idempotency_key_is_deterministic_and_scoped() {
        let target = Uuid::new_v4();
        let artifact_owner = Uuid::new_v4();
        let remote = Uuid::new_v4();
        let a = import_idempotency_key(target, artifact_owner, remote, "create");
        let b = import_idempotency_key(target, artifact_owner, remote, "create");
        assert_eq!(a, b);
        let c = import_idempotency_key(target, artifact_owner, remote, "update:3");
        assert_ne!(a, c);
        let d = import_idempotency_key(Uuid::new_v4(), artifact_owner, remote, "create");
        assert_ne!(a, d, "target owner must scope the key");
    }
}

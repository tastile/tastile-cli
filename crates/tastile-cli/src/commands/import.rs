//! `tastile import` — owner definition artifact import (core#410 / cli#54).
//!
//! Consumes the versioned JSON artifact produced by `export_owner_defs`
//! (tastile-core `crates-v1/cli`, `schema_version = 1`). `preview` parses
//! the artifact, refuses closed on semantics the write shape cannot
//! express, and diffs the artifact's sources against the remote owner so
//! the operator sees exactly what an apply would create or replace.
//!
//! Apply is intentionally not implemented yet: intra-artifact references
//! (flow → plan / relation → source) carry server UUIDs from the source
//! Core, and `POST /v1/source-tiles` assigns fresh IDs, so a correct apply
//! needs the stable-identity design tracked on cli#54 / core#410.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::Value;
use uuid::Uuid;

use crate::app::AppContext;
use crate::cli::{ImportArgs, ImportCommand};
use tastile_api::source_tiles::{SourceTileDefinition, SourceTileRead};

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
}

pub async fn run(cfg: tastile_config::Config, args: ImportArgs) -> Result<ExitCode> {
    let ctx = AppContext::load(cfg)?;
    match args.sub {
        ImportCommand::Preview { artifact, json } => preview(&ctx, &artifact, json).await,
    }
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

    // Remote diff: index live source tiles by id. CANCELLED tiles still
    // occupy the id space, so they are kept for the Revive classification.
    let remote = crate::app::list_source_tiles(ctx, None).await?;
    let remote_by_id: BTreeMap<Uuid, tastile_api::source_tiles::SourceTileRead> =
        remote.into_iter().map(|t| (t.source_tile_id, t)).collect();

    let mut entries = Vec::with_capacity(artifact.sources.len());
    for source in &artifact.sources {
        let write = &source.write;
        let action = match remote_by_id.get(&source.source_tile_id) {
            None => PlanAction::Create,
            Some(remote_tile) if remote_tile.source_state == 3 => PlanAction::Revive {
                remote_revision: remote_tile.revision,
            },
            Some(remote_tile) => {
                // Cheap first pass: identical title + revision means the
                // remote tile has not moved since a previous import.
                if remote_tile.title == write.source.title
                    && remote_tile.revision == write.source.revision
                {
                    PlanAction::Unchanged
                } else {
                    PlanAction::Update {
                        remote_revision: remote_tile.revision,
                    }
                }
            }
        };
        entries.push(PlanEntry {
            source_tile_id: source.source_tile_id,
            title: write.source.title.clone(),
            action,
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
                    format!("revive cancelled tile (remote revision {remote_revision})")
                }
            };
            crate::outln!("{}  {}  {}", entry.source_tile_id, action, entry.title);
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
        crate::outln!(
            "note: apply is not implemented yet (cli#54) — intra-artifact \
             references need the stable-identity design from core#410"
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
}

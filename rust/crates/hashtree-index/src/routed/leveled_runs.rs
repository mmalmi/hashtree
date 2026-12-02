//! Binary-carry leveled-run planner (`iris-social/post-search-v5-leveled-runs@1`).
//!
//! Serializes identically to `@hashtree/index`'s `PostSearchV5LeveledRunState` so
//! Rust and TypeScript indexers can resume directly from the same `state.sqlite`.

use std::collections::{BTreeMap, HashMap, HashSet};

use hashtree_core::{nhash_decode, nhash_encode};
use serde::{Deserialize, Serialize};

use super::{Result, RoutedError};

pub const LEVELED_RUN_STATE_FORMAT: &str = "iris-social/post-search-v5-leveled-runs@1";
pub const MAX_PUBLISHED_RUNS_PER_LEVEL: usize = 2;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LeveledRun {
    pub id: String,
    pub level: u32,
    pub oldest_batch: u64,
    pub newest_batch_exclusive: u64,
    pub root: String,
    pub document_count: u64,
    pub compacted_from_roots: Option<[String; 2]>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactionTask {
    pub id: String,
    pub output_level: u32,
    pub oldest_batch: u64,
    pub newest_batch_exclusive: u64,
    pub input_run_ids: [String; 2],
    pub input_roots: [String; 2],
    pub document_count: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LeveledRunState {
    pub format: String,
    pub batch_size: u64,
    pub next_batch: u64,
    pub runs: Vec<LeveledRun>,
    pub tasks: Vec<CompactionTask>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactionTransition {
    pub state: LeveledRunState,
    pub replayed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicationPlan {
    pub can_append_batch: bool,
    pub publishable: bool,
    pub runnable_tasks: Vec<CompactionTask>,
}

pub fn create_leveled_run_state(batch_size: u64) -> LeveledRunState {
    LeveledRunState {
        format: LEVELED_RUN_STATE_FORMAT.to_owned(),
        batch_size,
        next_batch: 0,
        runs: Vec::new(),
        tasks: Vec::new(),
    }
}

fn run_id(level: u32, oldest_batch: u64, newest_batch_exclusive: u64) -> String {
    format!("run:{level}:{oldest_batch}:{newest_batch_exclusive}")
}

fn task_id(output_level: u32, oldest_batch: u64, newest_batch_exclusive: u64) -> String {
    format!("compact:{output_level}:{oldest_batch}:{newest_batch_exclusive}")
}

fn canonical_root(nhash: &str) -> Result<String> {
    let decoded = nhash_decode(nhash)?;
    if decoded.decrypt_key.is_some() {
        return Err(RoutedError::Invalid(
            "leveled run root must be public nhash".into(),
        ));
    }
    Ok(nhash_encode(&decoded.hash)?)
}

fn level_span(level: u32) -> Result<u64> {
    1u64.checked_shl(level)
        .ok_or_else(|| RoutedError::Invalid("leveled run level overflow".into()))
}

fn plan_tasks(runs: &[LeveledRun]) -> Result<Vec<CompactionTask>> {
    let by_start: HashMap<(u32, u64), &LeveledRun> = runs
        .iter()
        .map(|run| ((run.level, run.oldest_batch), run))
        .collect();
    let mut tasks = Vec::new();
    for older in runs {
        let span = level_span(older.level)?;
        let double_span = span
            .checked_mul(2)
            .ok_or_else(|| RoutedError::Invalid("leveled run span overflow".into()))?;
        if older.oldest_batch % double_span != 0 {
            continue;
        }
        let Some(newer) = by_start.get(&(older.level, older.newest_batch_exclusive)) else {
            continue;
        };
        if newer.newest_batch_exclusive != older.oldest_batch + double_span {
            continue;
        }
        let output_level = older.level + 1;
        tasks.push(CompactionTask {
            id: task_id(
                output_level,
                older.oldest_batch,
                newer.newest_batch_exclusive,
            ),
            output_level,
            oldest_batch: older.oldest_batch,
            newest_batch_exclusive: newer.newest_batch_exclusive,
            input_run_ids: [older.id.clone(), newer.id.clone()],
            input_roots: [older.root.clone(), newer.root.clone()],
            document_count: older.document_count + newer.document_count,
        });
    }
    tasks.sort_by_key(|t| (t.output_level, t.oldest_batch, t.newest_batch_exclusive));
    Ok(tasks)
}

fn canonical_state(
    batch_size: u64,
    next_batch: u64,
    mut runs: Vec<LeveledRun>,
) -> Result<LeveledRunState> {
    runs.sort_by_key(|r| (r.oldest_batch, r.newest_batch_exclusive, r.level));
    let mut expected_batch = 0u64;
    for run in &runs {
        let span = level_span(run.level)?;
        if run.oldest_batch != expected_batch
            || run.oldest_batch % span != 0
            || run.newest_batch_exclusive != run.oldest_batch + span
        {
            return Err(RoutedError::Invalid(
                "leveled runs do not form contiguous aligned coverage".into(),
            ));
        }
        expected_batch = run.newest_batch_exclusive;
    }
    if expected_batch != next_batch {
        return Err(RoutedError::Invalid(format!(
            "leveled runs coverage {expected_batch} does not match nextBatch {next_batch}"
        )));
    }
    let tasks = plan_tasks(&runs)?;
    Ok(LeveledRunState {
        format: LEVELED_RUN_STATE_FORMAT.to_owned(),
        batch_size,
        next_batch,
        runs,
        tasks,
    })
}

pub fn append_batch_run(
    state: &LeveledRunState,
    batch: u64,
    root: &str,
    document_count: u64,
) -> Result<LeveledRunState> {
    if batch != state.next_batch {
        return Err(RoutedError::Invalid(format!(
            "expected batch {}, received {batch}",
            state.next_batch
        )));
    }
    if document_count == 0 || document_count > state.batch_size {
        return Err(RoutedError::Invalid(
            "batch document count out of range".into(),
        ));
    }
    let root = canonical_root(root)?;
    let newest = batch + 1;
    let mut runs = state.runs.clone();
    runs.push(LeveledRun {
        id: run_id(0, batch, newest),
        level: 0,
        oldest_batch: batch,
        newest_batch_exclusive: newest,
        root,
        document_count,
        compacted_from_roots: None,
    });
    canonical_state(state.batch_size, newest, runs)
}

pub fn complete_compaction(
    state: &LeveledRunState,
    task: &CompactionTask,
    output_root: &str,
) -> Result<CompactionTransition> {
    let output_root = canonical_root(output_root)?;
    let found = state.tasks.iter().find(|t| t.id == task.id);
    if found.is_none() {
        let out_id = run_id(
            task.output_level,
            task.oldest_batch,
            task.newest_batch_exclusive,
        );
        if let Some(existing) = state.runs.iter().find(|r| r.id == out_id) {
            if existing.root == output_root
                && existing.document_count == task.document_count
                && existing.compacted_from_roots.as_ref() == Some(&task.input_roots)
            {
                return Ok(CompactionTransition {
                    state: state.clone(),
                    replayed: true,
                });
            }
        }
        return Err(RoutedError::Invalid(format!(
            "unknown or stale compaction task {}",
            task.id
        )));
    }

    let input_ids: HashSet<&str> = task.input_run_ids.iter().map(String::as_str).collect();
    let mut runs: Vec<LeveledRun> = state
        .runs
        .iter()
        .filter(|r| !input_ids.contains(r.id.as_str()))
        .cloned()
        .collect();
    runs.push(LeveledRun {
        id: run_id(
            task.output_level,
            task.oldest_batch,
            task.newest_batch_exclusive,
        ),
        level: task.output_level,
        oldest_batch: task.oldest_batch,
        newest_batch_exclusive: task.newest_batch_exclusive,
        root: output_root,
        document_count: task.document_count,
        compacted_from_roots: Some(task.input_roots.clone()),
    });
    Ok(CompactionTransition {
        state: canonical_state(state.batch_size, state.next_batch, runs)?,
        replayed: false,
    })
}

pub fn plan_publication(state: &LeveledRunState) -> PublicationPlan {
    let mut counts: BTreeMap<u32, usize> = BTreeMap::new();
    for run in &state.runs {
        *counts.entry(run.level).or_insert(0) += 1;
    }
    let mut reserved = counts.clone();
    let mut runnable_tasks = Vec::new();
    for task in &state.tasks {
        let active_and_reserved = *reserved.get(&task.output_level).unwrap_or(&0);
        if active_and_reserved >= MAX_PUBLISHED_RUNS_PER_LEVEL {
            continue;
        }
        runnable_tasks.push(task.clone());
        reserved.insert(task.output_level, active_and_reserved + 1);
    }
    PublicationPlan {
        can_append_batch: *counts.get(&0).unwrap_or(&0) < MAX_PUBLISHED_RUNS_PER_LEVEL,
        publishable: counts
            .values()
            .all(|&count| count <= MAX_PUBLISHED_RUNS_PER_LEVEL),
        runnable_tasks,
    }
}

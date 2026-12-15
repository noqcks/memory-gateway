use std::collections::{BTreeMap, HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::auth::Principal;
use crate::models::{EventInput, SearchHit};
use crate::storage::{MemoryStore, StorageError};

/// Official `longmemeval_s_cleaned.json` question record format.
/// Note: `answer` and `has_answer` are deliberately ignored/stripped during ingestion
/// so retrieval cannot leak ground-truth answer labels.
#[derive(Debug, Clone, Deserialize)]
pub struct LongMemEvalQuestion {
    pub question_id: String,
    pub question_type: String,
    pub question: String,
    #[serde(default)]
    pub question_date: String,
    #[serde(default)]
    pub answer_session_ids: Vec<String>,
    #[serde(default)]
    pub haystack_session_ids: Vec<String>,
    #[serde(default)]
    pub haystack_dates: Vec<String>,
    #[serde(default)]
    pub haystack_sessions: Vec<Vec<LongMemEvalTurn>>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct LongMemEvalTurn {
    pub role: String,
    pub content: String,
    /// Present in LongMemEval JSON — intentionally unused and never persisted during ingestion.
    #[serde(default, rename = "has_answer")]
    pub _has_answer_ignored: Option<bool>,
}

impl LongMemEvalQuestion {
    /// LongMemEval marks unanswerable cases with `_abs` suffix or an empty `answer_session_ids`.
    pub fn is_unanswerable(&self) -> bool {
        self.question_id.ends_with("_abs") || self.answer_session_ids.is_empty()
    }
}

#[derive(Debug, Clone, Copy)]
pub struct AbstentionPolicy {
    /// Minimum BM25 score of the top returned session required to answer (else abstain).
    pub min_top_score: f64,
    /// Minimum fraction of non-stopword query terms matched in the top returned session.
    pub min_top_term_ratio: f64,
}

impl Default for AbstentionPolicy {
    fn default() -> Self {
        Self {
            min_top_score: 1.0,
            min_top_term_ratio: 0.35,
        }
    }
}

impl AbstentionPolicy {
    pub fn should_abstain(&self, hits: &[SearchHit]) -> bool {
        let Some(top) = hits.first() else {
            return true;
        };
        top.score < self.min_top_score || top.matched_term_ratio < self.min_top_term_ratio
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuestionEvalRecord {
    pub question_id: String,
    pub question_type: String,
    pub unanswerable: bool,
    pub completed: bool,
    pub gold_session_ids: Vec<String>,
    pub returned_session_ids_top5: Vec<String>,
    pub strict_recall_all_at_5: Option<bool>,
    pub fractional_recall_at_5: Option<f64>,
    pub any_hit_at_5: Option<bool>,
    pub abstained: bool,
    pub top_score: f64,
    pub top_term_ratio: f64,
    pub ingested_sessions: usize,
    pub coalesced_duplicate_sessions: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CategoryMetrics {
    pub answerable: usize,
    pub completed: usize,
    pub strict_recall_all_at_5_hits: usize,
    pub strict_recall_all_at_5_rate: f64,
    pub fractional_recall_at_5: f64,
    pub any_hit_at_5_hits: usize,
    pub any_hit_at_5_rate: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AbstentionMetrics {
    pub unanswerable_total: usize,
    pub unanswerable_abstained: usize,
    pub unanswerable_abstention_rate: f64,
    pub answerable_total: usize,
    pub answerable_false_abstentions: usize,
    pub answerable_false_abstention_rate: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvalSummary {
    pub total_attempted: usize,
    pub total_completed: usize,
    pub coverage_rate: f64,
    pub answerable_count: usize,
    pub unanswerable_count: usize,
    pub strict_recall_all_at_5: f64,
    pub strict_recall_all_at_5_hits: usize,
    pub fractional_recall_at_5: f64,
    pub any_hit_at_5: f64,
    pub any_hit_at_5_hits: usize,
    pub by_category: BTreeMap<String, CategoryMetrics>,
    pub abstention: AbstentionMetrics,
    pub total_r2_batches_written: usize,
    pub total_search_queries: usize,
    pub total_llm_model_calls: usize,
}

/// Converts a single LongMemEval question haystack into validated gateway events,
/// stripping answer labels, retaining opaque `source_session_id` and `session_date`,
/// and coalescing duplicate distractor session IDs (matching the 2026-10-28 reference contract).
pub fn prepare_haystack_events(
    project_id: &str,
    q: &LongMemEvalQuestion,
) -> (Vec<EventInput>, usize, usize) {
    let mut events = Vec::new();
    let mut seen_session_ids: HashSet<String> = HashSet::new();
    let mut ingested_sessions = 0usize;
    let mut coalesced_duplicates = 0usize;

    for (s_idx, turns) in q.haystack_sessions.iter().enumerate() {
        let source_sid = q
            .haystack_session_ids
            .get(s_idx)
            .cloned()
            .unwrap_or_else(|| format!("sess-{}", s_idx));

        // Coalesce repeated identical distractor session IDs
        if !seen_session_ids.insert(source_sid.clone()) {
            coalesced_duplicates += 1;
            continue;
        }
        ingested_sessions += 1;

        let session_date = q
            .haystack_dates
            .get(s_idx)
            .cloned()
            .unwrap_or_default();

        for (t_idx, turn) in turns.iter().enumerate() {
            if turn.content.trim().is_empty() {
                continue;
            }
            events.push(EventInput {
                event_id: Some(format!("{}_s{}_t{}", project_id, s_idx, t_idx)),
                ts: None,
                project_id: project_id.to_string(),
                repo_url: None,
                session_id: source_sid.clone(),
                source_session_id: Some(source_sid.clone()),
                session_date: Some(session_date.clone()),
                turn_index: Some(t_idx as i64),
                agent: Some("longmemeval-loader".to_string()),
                tool: "longmemeval-loader".to_string(),
                model: "none".to_string(),
                role: turn.role.clone(),
                event_type: "turn".to_string(),
                pr_ref: None,
                files: Vec::new(),
                // Explicitly do NOT copy any `has_answer` / answer metadata into content.
                content: turn.content.clone(),
            });
        }
    }

    (events, ingested_sessions, coalesced_duplicates)
}

/// Evaluates a single LongMemEval-S question through the real `MemoryStore`
/// (batch Parquet write -> R2 -> DuckDB cache -> BM25 session search).
pub async fn evaluate_question_on_store(
    store: &MemoryStore,
    principal: &Principal,
    project_id: &str,
    q: &LongMemEvalQuestion,
    abstention_policy: AbstentionPolicy,
) -> Result<(QuestionEvalRecord, usize), StorageError> {
    let (inputs, ingested_sessions, coalesced_duplicates) = prepare_haystack_events(project_id, q);

    let mut validated = Vec::with_capacity(inputs.len());
    for inp in inputs {
        if let Ok(rec) = inp.into_validated_record(&principal.id) {
            validated.push(rec);
        }
    }

    // Write in chunks of <= 1000 records per Parquet batch to stay well under per-batch limits.
    let mut batches_written = 0usize;
    for chunk in validated.chunks(1000) {
        if !chunk.is_empty() {
            store.save_events_batch(principal, chunk.to_vec()).await?;
            batches_written += 1;
        }
    }

    // Direct retrieval query preserving distinct `source_session_id` provenance (top-5).
    let hits = store
        .search(principal, &q.question, Some(project_id), None, false, true, 5)
        .await?;

    let mut returned_top5 = Vec::new();
    let mut dedup = HashSet::new();
    for h in &hits {
        let sid = h
            .source_session_id
            .clone()
            .or_else(|| h.session_id.clone())
            .unwrap_or_else(|| h.id.clone());
        if dedup.insert(sid.clone()) {
            returned_top5.push(sid);
            if returned_top5.len() == 5 {
                break;
            }
        }
    }

    let top_score = hits.first().map(|h| h.score).unwrap_or(0.0);
    let top_term_ratio = hits.first().map(|h| h.matched_term_ratio).unwrap_or(0.0);
    let abstained = abstention_policy.should_abstain(&hits);
    let unanswerable = q.is_unanswerable();

    let (strict_all, frac, any_hit) = if unanswerable {
        (None, None, None)
    } else {
        let gold_set: HashSet<&str> = q.answer_session_ids.iter().map(|s| s.as_str()).collect();
        let ret_set: HashSet<&str> = returned_top5.iter().map(|s| s.as_str()).collect();
        let found = gold_set.iter().filter(|g| ret_set.contains(*g)).count();
        let total_gold = gold_set.len().max(1);
        (
            Some(found == gold_set.len()),
            Some((found as f64) / (total_gold as f64)),
            Some(found > 0),
        )
    };

    Ok((
        QuestionEvalRecord {
            question_id: q.question_id.clone(),
            question_type: q.question_type.clone(),
            unanswerable,
            completed: true,
            gold_session_ids: q.answer_session_ids.clone(),
            returned_session_ids_top5: returned_top5,
            strict_recall_all_at_5: strict_all,
            fractional_recall_at_5: frac,
            any_hit_at_5: any_hit,
            abstained,
            top_score,
            top_term_ratio,
            ingested_sessions,
            coalesced_duplicate_sessions: coalesced_duplicates,
        },
        batches_written,
    ))
}

/// Aggregates per-question records into official LongMemEval-S direct-retrieval metrics:
/// - Excludes unanswerable cases from recall@5 metrics (included in coverage).
/// - Reports abstention separately (unanswerable abstention rate & answerable false-abstention rate).
pub fn summarize_results(
    records: &[QuestionEvalRecord],
    total_r2_batches_written: usize,
) -> EvalSummary {
    let total_attempted = records.len();
    let total_completed = records.iter().filter(|r| r.completed).count();
    let coverage_rate = if total_attempted == 0 {
        0.0
    } else {
        (total_completed as f64) / (total_attempted as f64)
    };

    let mut answerable_count = 0usize;
    let mut unanswerable_count = 0usize;
    let mut strict_hits = 0usize;
    let mut any_hits = 0usize;
    let mut frac_sum = 0.0f64;

    let mut unanswerable_abstained = 0usize;
    let mut answerable_false_abstentions = 0usize;

    let mut cat_accum: HashMap<String, (usize, usize, usize, usize, f64)> = HashMap::new();

    for r in records {
        if r.unanswerable {
            unanswerable_count += 1;
            if r.abstained {
                unanswerable_abstained += 1;
            }
            continue;
        }

        answerable_count += 1;
        if r.abstained {
            answerable_false_abstentions += 1;
        }

        let entry = cat_accum
            .entry(r.question_type.clone())
            .or_insert((0, 0, 0, 0, 0.0));
        entry.0 += 1;
        if r.completed {
            entry.1 += 1;
        }
        if r.strict_recall_all_at_5 == Some(true) {
            strict_hits += 1;
            entry.2 += 1;
        }
        if r.any_hit_at_5 == Some(true) {
            any_hits += 1;
            entry.3 += 1;
        }
        let frac = r.fractional_recall_at_5.unwrap_or(0.0);
        frac_sum += frac;
        entry.4 += frac;
    }

    let mut by_category = BTreeMap::new();
    for (cat, (ans, comp, s_hits, a_hits, f_sum)) in cat_accum {
        let denom = ans.max(1) as f64;
        by_category.insert(
            cat,
            CategoryMetrics {
                answerable: ans,
                completed: comp,
                strict_recall_all_at_5_hits: s_hits,
                strict_recall_all_at_5_rate: (s_hits as f64) / denom,
                fractional_recall_at_5: f_sum / denom,
                any_hit_at_5_hits: a_hits,
                any_hit_at_5_rate: (a_hits as f64) / denom,
            },
        );
    }

    let ans_denom = answerable_count.max(1) as f64;
    let unans_denom = unanswerable_count.max(1) as f64;

    EvalSummary {
        total_attempted,
        total_completed,
        coverage_rate,
        answerable_count,
        unanswerable_count,
        strict_recall_all_at_5: (strict_hits as f64) / ans_denom,
        strict_recall_all_at_5_hits: strict_hits,
        fractional_recall_at_5: frac_sum / ans_denom,
        any_hit_at_5: (any_hits as f64) / ans_denom,
        any_hit_at_5_hits: any_hits,
        by_category,
        abstention: AbstentionMetrics {
            unanswerable_total: unanswerable_count,
            unanswerable_abstained,
            unanswerable_abstention_rate: if unanswerable_count == 0 {
                0.0
            } else {
                (unanswerable_abstained as f64) / unans_denom
            },
            answerable_total: answerable_count,
            answerable_false_abstentions,
            answerable_false_abstention_rate: if answerable_count == 0 {
                0.0
            } else {
                (answerable_false_abstentions as f64) / ans_denom
            },
        },
        total_r2_batches_written,
        total_search_queries: total_completed,
        total_llm_model_calls: 0,
    }
}

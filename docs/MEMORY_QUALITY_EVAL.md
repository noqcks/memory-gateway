# Memory-Quality Evaluation — LongMemEval-S Direct Retrieval

This evaluation measures **retrieval and abstention quality** independently of functional, security, and persistence tests. Functional/security tests live in `tests/e2e_tests.rs`; memory-quality evaluation code lives separately in `src/eval.rs`, `src/bin/eval_longmemeval.rs`, and `tests/memory_quality_eval_tests.rs`.

Methodology follows the direct-retrieval contract documented in [`rohitg00/agentmemory` (`2026-10-28-retrieval-evaluation.md`)](https://github.com/rohitg00/agentmemory/blob/main/docs/benchmarks/2026-10-28-retrieval-evaluation.md).

---

## 1. Dataset, Provenance, and Metric Contract

- **Target benchmark:** `longmemeval_s_cleaned.json` (not redistributed in this repo; expected SHA-256: `d6f21ea9d60a0d56f34a05b609c79c88a451d2ae03597821ea3d5a9678c3a442`).
  - **500 total questions:** **470 answerable** across 6 categories + **30 unanswerable** (`_abs` suffix / empty `answer_session_ids`):
    - `single-session-user` (64), `single-session-assistant` (56), `single-session-preference` (30), `knowledge-update` (72), `temporal-reasoning` (127), `multi-session` (121).
- **Gateway ingestion & provenance rules (`src/eval.rs`, `src/models.rs`, `src/storage.rs`):**
  - Preserves exact opaque `source_session_id` (from `haystack_session_ids`), `session_date` (from `haystack_dates`), and `turn_index` in both R2 Parquet and DuckDB `events`.
  - Strips `answer` and `has_answer` labels completely during loading so ground-truth labels cannot leak into indexed text.
  - Coalesces repeated identical distractor session IDs (matching the 13 repeated distractor IDs in LongMemEval-S).
  - Evaluates each question in a fresh isolated DuckDB index so cross-question contamination is impossible.
- **Retrieval metrics (470 answerable questions ONLY; unanswerable cases excluded):**
  - **Strict recall-all@5:** Fraction of answerable questions where *every* gold `answer_session_id` appears in the first 5 **distinct** returned `source_session_id`s.
  - **Fractional recall@5:** Mean of `|gold ∩ top5_distinct_sessions| / |gold|`.
  - **Any-hit@5:** Fraction of answerable questions with at least one gold `answer_session_id` in the top 5 distinct returned sessions.
  - **By-category breakdown:** All three metrics reported per category (`single-session-user`, `single-session-assistant`, `single-session-preference`, `knowledge-update`, `temporal-reasoning`, `multi-session`).
  - **Coverage:** `total_completed / total_attempted` across all 500 questions (including the 30 unanswerable cases).
- **Separate abstention evaluation (30 unanswerable `_abs` cases + false-abstention check):**
  - `POST /v1/search` (`group_by_session: true`) returns both the DuckDB IDF-weighted BM25-style `score` and `matched_term_ratio` (`matched_terms / query_term_count`) for each returned session.
  - `AbstentionPolicy` (`min_top_score`, `min_top_term_ratio`) abstains when top evidence falls below threshold and reports:
    - **Unanswerable abstention rate** (true abstentions on the 30 `_abs` cases), and
    - **Answerable false-abstention rate** (incorrect abstentions on the 470 answerable cases).

---

## 2. Gateway Services & Model Calls Exercised

### What a Direct-Retrieval Run Actually Exercises
| Component | Exercised in Local Eval (`eval_longmemeval`) | Exercised in Optional Live Cloudflare Run |
| :--- | :--- | :--- |
| **Gateway ingestion (`save_events_batch` / `POST /v1/events/batch`)** | Yes (Parquet export via DuckDB + AWS SigV4 `PutObject`) | Yes (plus Edge Worker + `GatewayDO` proxy) |
| **Gateway retrieval (`search(..., group_by_session=true)` / `POST /v1/search`)** | Yes (DuckDB IDF-weighted BM25 SQL over distinct `source_session_id`s) | Yes (plus Edge Worker + `GatewayDO` proxy) |
| **Object storage (R2)** | In-process Rust mock R2 S3 server (`$0`) | Private Cloudflare R2 bucket |
| **LLM model calls** | **0 calls** | **0 calls** |
| **Hooks, sidecars, vector embeddings, LLM reader/judge** | **Not exercised** (by design for direct retrieval) | **Not exercised** (unless a separate reader/judge stage is added later) |

---

## 3. Expected Request Counts, Storage & Cost Estimate for One Full 500-Question Run

> **IMPORTANT:** All counts and dollar figures below are **estimates/projections** derived from the LongMemEval-S dataset size (~500 questions, ~45–50 sessions/question, ~115K tokens/haystack) and published [Cloudflare R2 pricing](https://developers.cloudflare.com/r2/pricing/) (verified Dec 14, 2026). **No billable Cloudflare evaluation has been run, and no live Cloudflare costs have been measured.**

### Projected Volume (1 Full 500-Question LongMemEval-S Direct-Retrieval Run)
- **Raw dataset size:** ~230 MB JSON (~57.5M tokens across all 500 per-question haystacks).
- **Compressed Parquet size in R2:** ~70–100 MB (~0.1 GB) if all 500 isolated haystacks are retained simultaneously.
- **Ingestion batches (`POST /v1/events/batch` → R2 Class A `PutObject`):**
  - **Chunked per-question batching (default in `src/eval.rs`, ≤1,000 turns/Parquet file):** ~1–2 batches per question → **~500–1,000 `PutObject` ops** (and ~500–1,000 HTTP ingest calls).
  - **If flushed 1 Parquet file per haystack session instead:** ~45–50 sessions × 500 questions → **~22,500–25,000 `PutObject` ops**.
- **Retrieval queries (`POST /v1/search`):** **500 queries** (served from the warm DuckDB cache → **0 R2 Class B `GetObject` ops** during query; up to ~500–25,000 `GetObject` ops only if doing a full cold cache rebuild from R2).
- **LLM model calls:** **0 calls** (pure direct retrieval + threshold abstention).

### Projected Cost Breakdown (Estimated, NOT Measured Live)

| Execution Mode | R2 Storage (~0.1 GB) | R2 Class A Ops (~1K–25K) | R2 Class B Ops (0–25K) | R2 Egress | Compute / Platform | LLM Calls | Projected Total |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| **Local (`eval_longmemeval` + mock R2)** *(recommended first)* | \$0.00 | \$0.00 | \$0.00 | \$0.00 | Local Mac (\$0.00) | 0 (\$0.00) | **\$0.00** |
| **Live Cloudflare (direct retrieval, within free tiers)** | \$0.00 *(10 GB free tier; \$0.002 overage at \$0.0185/GB)* | \$0.00 *(1M free tier; \$0.005–\$0.11 overage at \$4.50/M)* | \$0.00 *(10M free tier; <\$0.01 overage at \$0.36/M)* | \$0.00 *(always free)* | Requires Workers Paid plan (**\$5/mo base**) + ~5–15 min of 1 `standard-1` Container (est. **<\$0.25** incremental, *unmeasured*) | 0 (\$0.00) | **\$0.00–\$0.25 incremental** *(plus \$5/mo Workers Paid base if not already active)* |
| **Future optional LLM reader + judge extension** *(not built)* | Same | Same | Same | \$0.00 | Same | ~1,000 calls (500 reader + 500 judge) | Dominated by LLM tokens (est. ~\$5–\$40 depending on model tier) |

---

## 4. Measured Results vs. Unmeasured Benchmarks

### Measured Locally (Synthetic Fixture ONLY — NOT Real LongMemEval-S!)
Running `cargo test --test memory_quality_eval_tests` executes an **8-question synthetic fixture** (1 question per LongMemEval-S category + 2 unanswerable `_abs` cases + 1 duplicate distractor session) through the real Rust + DuckDB + mock R2 stack:
- **Purpose:** Verifies loader hygiene (answer-label stripping, duplicate distractor coalescing, `source_session_id` / `session_date` provenance), exact metric math (strict recall-all@5, fractional recall@5, any-hit@5, category breakdown, coverage), and separate unanswerable abstention scoring.
- **Not a benchmark claim:** Passing 100% on an 8-question synthetic regression fixture does **not** predict real LongMemEval-S scores.

### Not Yet Measured
- **Full 500-question `longmemeval_s_cleaned.json` scores** (strict recall-all@5, fractional recall@5, any-hit@5 by category, and 30-case `_abs` abstention curve) — run locally for \$0 after downloading the dataset:
  ```bash
  # Local $0 run (does NOT touch Cloudflare or call any LLM):
  cargo run --release --bin eval_longmemeval -- --data /path/to/longmemeval_s_cleaned.json
  ```
- **Live Cloudflare latency, cold-start behavior, and actual metered Cloudflare Container cost** — intentionally blocked pending your explicit account verification and deployment approval.

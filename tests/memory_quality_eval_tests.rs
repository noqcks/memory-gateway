//! Memory-quality evaluation tests (strictly separate from functional/security tests in `e2e_tests.rs`).
//!
//! Exercises the LongMemEval-S direct-retrieval evaluation harness against a synthetic
//! multi-category fixture covering all 6 official LongMemEval-S categories plus
//! unanswerable (`_abs`) abstention cases, duplicate distractor coalescing, and
//! source-session provenance preservation — 100% locally with zero Cloudflare or LLM calls.

mod mock_r2;

use tempfile::TempDir;

use memory_gateway::auth::{sha256_hex, Permission, TokenPolicy, TokenRegistry};
use memory_gateway::config::R2Config;
use memory_gateway::eval::{
    evaluate_question_on_store, prepare_haystack_events, summarize_results, AbstentionPolicy,
    LongMemEvalQuestion, LongMemEvalTurn,
};
use memory_gateway::r2::R2Client;
use memory_gateway::storage::MemoryStore;

const DUMMY_KEY: &str = "DUMMY_EVAL_ACCESS_KEY";
const DUMMY_SECRET: &str = "DUMMY_EVAL_SECRET_KEY";
const EVAL_TOKEN: &str = "dummy-eval-token-0001";

fn eval_principal() -> memory_gateway::auth::Principal {
    let reg = TokenRegistry::from_policies(vec![TokenPolicy {
        id: "eval-runner".to_string(),
        token_sha256: sha256_hex(EVAL_TOKEN),
        permissions: vec![
            Permission::EventsWrite,
            Permission::SearchRead,
            Permission::QueryRead,
        ],
        allowed_projects: vec!["*".to_string()],
    }])
    .unwrap();
    reg.authenticate(EVAL_TOKEN).unwrap()
}

fn distractors() -> (Vec<String>, Vec<String>, Vec<Vec<LongMemEvalTurn>>) {
    let ids = vec![
        "dist-01".to_string(),
        "dist-02".to_string(),
        "dist-02".to_string(), // Intentional duplicate distractor ID to verify coalescing
        "dist-03".to_string(),
        "dist-04".to_string(),
        "dist-05".to_string(),
        "dist-06".to_string(),
    ];
    let dates = vec![
        "2026/01/05 (Mon) 09:00".to_string(),
        "2026/01/12 (Mon) 10:00".to_string(),
        "2026/01/12 (Mon) 10:00".to_string(),
        "2026/01/19 (Mon) 11:00".to_string(),
        "2026/01/26 (Mon) 14:00".to_string(),
        "2026/02/02 (Mon) 16:00".to_string(),
        "2026/02/09 (Mon) 18:00".to_string(),
    ];
    let sessions = vec![
        vec![LongMemEvalTurn {
            role: "user".to_string(),
            content: "Let's plan our summer hiking gear checklist with waterproof boots.".to_string(),
            _has_answer_ignored: Some(false),
        }],
        vec![LongMemEvalTurn {
            role: "user".to_string(),
            content: "Can you suggest a sourdough bread hydration schedule for weekends?".to_string(),
            _has_answer_ignored: Some(false),
        }],
        vec![LongMemEvalTurn {
            role: "user".to_string(),
            content: "Can you suggest a sourdough bread hydration schedule for weekends?".to_string(),
            _has_answer_ignored: Some(false),
        }],
        vec![LongMemEvalTurn {
            role: "assistant".to_string(),
            content: "Here is a basic potted basil watering routine for kitchen windowsills.".to_string(),
            _has_answer_ignored: Some(false),
        }],
        vec![LongMemEvalTurn {
            role: "user".to_string(),
            content: "Comparing bicycle tire pressures for gravel trails in autumn.".to_string(),
            _has_answer_ignored: Some(false),
        }],
        vec![LongMemEvalTurn {
            role: "assistant".to_string(),
            content: "Overview of classical piano etudes and metronome practice intervals.".to_string(),
            _has_answer_ignored: Some(false),
        }],
        vec![LongMemEvalTurn {
            role: "user".to_string(),
            content: "Tips for organizing vinyl records alphabetically by jazz label.".to_string(),
            _has_answer_ignored: Some(false),
        }],
    ];
    (ids, dates, sessions)
}

fn synthetic_longmemeval_fixture() -> Vec<LongMemEvalQuestion> {
    let make_q = |id: &str,
                  qtype: &str,
                  question: &str,
                  gold_ids: Vec<&str>,
                  extra: Vec<(&str, &str, &str, &str)>|
     -> LongMemEvalQuestion {
        let (mut ids, mut dates, mut sessions) = distractors();
        for (sid, date, role, text) in extra {
            ids.push(sid.to_string());
            dates.push(date.to_string());
            sessions.push(vec![LongMemEvalTurn {
                role: role.to_string(),
                content: text.to_string(),
                _has_answer_ignored: Some(true), // Must NEVER leak into ingested content
            }]);
        }
        LongMemEvalQuestion {
            question_id: id.to_string(),
            question_type: qtype.to_string(),
            question: question.to_string(),
            question_date: "2026/05/01 (Fri) 12:00".to_string(),
            answer_session_ids: gold_ids.into_iter().map(String::from).collect(),
            haystack_session_ids: ids,
            haystack_dates: dates,
            haystack_sessions: sessions,
        }
    };

    vec![
        // 1. single-session-user
        make_q(
            "q-ssu-1",
            "single-session-user",
            "Which coffee roaster did I subscribe to for espresso beans?",
            vec!["gold-ssu-1"],
            vec![(
                "gold-ssu-1",
                "2026/02/15 (Sun) 08:30",
                "user",
                "I just subscribed to Heartwood Roasters for biweekly espresso beans.",
            )],
        ),
        // 2. single-session-assistant
        make_q(
            "q-ssa-1",
            "single-session-assistant",
            "What DuckDB flag did you recommend to prevent external file access?",
            vec!["gold-ssa-1"],
            vec![(
                "gold-ssa-1",
                "2026/02/20 (Fri) 14:10",
                "assistant",
                "Set enable_external_access = false and lock_configuration = true in DuckDB to prevent external file access.",
            )],
        ),
        // 3. single-session-preference
        make_q(
            "q-ssp-1",
            "single-session-preference",
            "What programming language do I prefer for backend memory services?",
            vec!["gold-ssp-1"],
            vec![(
                "gold-ssp-1",
                "2026/02/22 (Sun) 11:00",
                "user",
                "For backend memory services I strongly prefer Rust over Python.",
            )],
        ),
        // 4. knowledge-update
        make_q(
            "q-ku-1",
            "knowledge-update",
            "What hostname are we using for the memory gateway now?",
            vec!["gold-ku-old", "gold-ku-new"],
            vec![
                (
                    "gold-ku-old",
                    "2026/03/01 (Sun) 10:00",
                    "user",
                    "Earlier we tested mem-dev.example.org as the temporary hostname for the memory gateway.",
                ),
                (
                    "gold-ku-new",
                    "2026/04/10 (Fri) 15:00",
                    "user",
                    "Updated hostname: the memory gateway now uses memory.example.org permanently.",
                ),
            ],
        ),
        // 5. temporal-reasoning
        make_q(
            "q-tr-1",
            "temporal-reasoning",
            "In March 2026, which database migration fixed the checkout latency spike?",
            vec!["gold-tr-1"],
            vec![(
                "gold-tr-1",
                "2026/03/18 (Wed) 17:45",
                "assistant",
                "In March 2026, migration 042_composite_checkout_idx resolved the checkout latency spike.",
            )],
        ),
        // 6. multi-session (requires BOTH gold sessions in top-5 for strict recall-all@5)
        make_q(
            "q-ms-1",
            "multi-session",
            "Compare the authentication choices we picked for Codex and Antigravity Remote Agents.",
            vec!["gold-ms-codex", "gold-ms-ag"],
            vec![
                (
                    "gold-ms-codex",
                    "2026/04/01 (Wed) 09:15",
                    "assistant",
                    "For Codex CLI authentication to the gateway, we picked bearer_token_env_var with per-agent Bearer tokens.",
                ),
                (
                    "gold-ms-ag",
                    "2026/04/03 (Fri) 10:20",
                    "assistant",
                    "For Antigravity Remote Agents authentication, we picked host-scoped Network Secrets injecting Bearer headers.",
                ),
            ],
        ),
        // 7 & 8. Unanswerable (_abs) cases — excluded from recall metrics, tested for abstention
        make_q(
            "q-unans-1_abs",
            "single-session-user",
            "What was the license plate number of my rented submarine in Reykjavik?",
            vec![],
            vec![],
        ),
        make_q(
            "q-unans-2_abs",
            "multi-session",
            "Which quantum teleportation satellite did we launch from Antarctica?",
            vec![],
            vec![],
        ),
    ]
}

#[tokio::test]
async fn test_longmemeval_direct_retrieval_metrics_provenance_and_abstention() {
    let fixture = synthetic_longmemeval_fixture();

    // 1. Verify loader strips answer labels and coalesces duplicate distractor IDs
    let (prepared, ingested_sessions, coalesced) = prepare_haystack_events("chk-0", &fixture[0]);
    assert_eq!(coalesced, 1, "expected 1 duplicate distractor session to be coalesced");
    assert_eq!(ingested_sessions, 7, "6 unique distractors + 1 gold session");
    for ev in &prepared {
        assert!(!ev.content.contains("has_answer"));
        assert!(ev.source_session_id.is_some());
        assert!(ev.session_date.is_some());
    }

    // 2. Run full synthetic LongMemEval-S evaluation through real DuckDB + mock R2
    let mock_r2 = mock_r2::start_mock_r2(DUMMY_KEY).await;
    let principal = eval_principal();
    let policy = AbstentionPolicy::default();

    let mut records = Vec::new();
    let mut total_batches = 0usize;

    for (idx, q) in fixture.iter().enumerate() {
        let tmp = TempDir::new().unwrap();
        let r2 = R2Client::new(R2Config {
            endpoint: mock_r2.endpoint.clone(),
            bucket: format!("synthetic-lme-q{}", idx),
            region: "auto".to_string(),
            access_key_id: DUMMY_KEY.to_string(),
            secret_access_key: DUMMY_SECRET.to_string(),
        })
        .unwrap();
        let store = MemoryStore::new(
            std::env::var("DUCKDB_BIN").unwrap_or_else(|_| "duckdb".to_string()),
            tmp.path().join("eval.duckdb"),
            10_000,
            200,
            r2,
        )
        .await
        .unwrap();

        let proj = format!("eval-q{}", idx);
        let (rec, batches) = evaluate_question_on_store(&store, &principal, &proj, q, policy)
            .await
            .unwrap();
        total_batches += batches;
        records.push(rec);
    }

    let summary = summarize_results(&records, total_batches);

    // Coverage includes all 8 questions (6 answerable + 2 unanswerable)
    assert_eq!(summary.total_attempted, 8);
    assert_eq!(summary.total_completed, 8);
    assert_eq!(summary.coverage_rate, 1.0);
    assert_eq!(summary.answerable_count, 6);
    assert_eq!(summary.unanswerable_count, 2);
    assert_eq!(summary.total_llm_model_calls, 0);

    // Recall metrics exclude unanswerable cases and cover all 6 categories
    assert_eq!(summary.by_category.len(), 6);
    assert_eq!(summary.strict_recall_all_at_5_hits, 6);
    assert_eq!(summary.strict_recall_all_at_5, 1.0);
    assert_eq!(summary.fractional_recall_at_5, 1.0);
    assert_eq!(summary.any_hit_at_5, 1.0);

    // Separate abstention evaluation: 100% abstention on unanswerable, 0% false abstention on answerable
    assert_eq!(summary.abstention.unanswerable_total, 2);
    assert_eq!(summary.abstention.unanswerable_abstained, 2);
    assert_eq!(summary.abstention.unanswerable_abstention_rate, 1.0);
    assert_eq!(summary.abstention.answerable_false_abstentions, 0);
    assert_eq!(summary.abstention.answerable_false_abstention_rate, 0.0);
}

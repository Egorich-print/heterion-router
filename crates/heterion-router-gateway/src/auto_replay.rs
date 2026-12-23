//! Live-catalog replay harness (W2) and task-class accuracy probe.
//!
//! Gated by env vars so CI never runs them.
//! HETERION_LIVE_POOL: path to live_pool.tsv (scripts/export_live_pool.py).
//! HETERION_LIVE_TASKS: path to task_set.json.
//! HETERION_REPLAY_OUT: optional path to write results TSV.
//!
//! The replay calls the REAL production functions:
//!   - auto_intelligence::rank_candidates      (B0)
//!   - auto_intelligence::rank_candidates_b1  (B1)
//!
//! B1 runs twice. Pass 1 uses the live profile store (empty in prod).
//! Pass 2 uses synthetic evidence proportional to the AA score, to expose the mechanism.
#![cfg(test)]

use std::collections::BTreeMap;

use crate::auto_intelligence::{
    AdmittedCandidate, B1Policy, BinaryEvidence, Candidate, CostClass, ProfileKey, Request,
    SkillWeight, VariantKey, rank_candidates, rank_candidates_b1,
};
use crate::inspector::{AgentStage, RequestInspection};
use crate::task_class::{TaskClass, classify_routing_task};

fn load_pool(path: &str) -> Vec<(String, String, f64, bool, bool, bool, bool)> {
    // (model_id, provider, score, reasoning, tools, vision, free_route)
    let text = std::fs::read_to_string(path).expect("live_pool.tsv");
    let mut out = Vec::new();
    for (i, line) in text.lines().enumerate() {
        if i == 0 {
            continue;
        }
        let cols: Vec<&str> = line.split('\t').collect();
        if cols.len() < 7 {
            continue;
        }
        let score = cols[3].parse().unwrap_or(0.0);
        out.push((
            cols[0].to_string(),
            cols[1].to_string(),
            score,
            cols[4] == "1",
            cols[5] == "1",
            cols[6] == "1",
            cols.get(8).map(|c| *c == "1").unwrap_or(false),
        ));
    }
    out
}

#[test]
fn live_catalog_replay() {
    let pool_path = std::env::var("HETERION_LIVE_POOL")
        .unwrap_or_else(|_| "docs/research/auto-routing-mcode/run-2026-12-23/live_pool.tsv".into());
    let tasks_path = std::env::var("HETERION_LIVE_TASKS")
        .unwrap_or_else(|_| "docs/research/auto-routing-mcode/run-2026-12-23/task_set.json".into());
    let out_path = std::env::var("HETERION_REPLAY_OUT").ok();

    if !std::path::Path::new(&pool_path).exists() {
        println!("skip: live pool not found at {pool_path}");
        return;
    }
    let pool = load_pool(&pool_path);
    let raw = std::fs::read_to_string(&tasks_path).expect("task_set.json");
    let value: serde_json::Value = serde_json::from_str(&raw).expect("task_set.json parse");
    let classes = value
        .get("classes")
        .and_then(|c| c.as_object())
        .expect("classes object");

    let mut lines = vec![
        "class\tb0_winner\tb1_empty_winner\tb1_synthetic_winner\tb0_top3\tsynthetic_changed"
            .to_string(),
    ];
    let mut changed_syn = 0usize;
    let mut empty_classes = 0usize;

    for (class_name, class_def) in classes {
        let class = TaskClass::parse_hint(class_name).unwrap_or(TaskClass::General);
        let demands = class_def.get("demands").and_then(|d| d.as_object());
        let required: Vec<(String, f64)> = demands
            .map(|m| {
                m.iter()
                    .filter_map(|(k, v)| v.as_f64().map(|f| (k.clone(), f)))
                    .collect()
            })
            .unwrap_or_default();
        let primary = required.first().map(|(k, _)| k.as_str());

        let ids: Vec<String> = pool.iter().map(|r| format!("{}:{}", r.1, r.0)).collect();
        let id_refs: Vec<&str> = ids.iter().map(|s| s.as_str()).collect();
        let candidates: Vec<Candidate<'_>> = pool
            .iter()
            .zip(id_refs.iter())
            .map(|(row, &id)| Candidate {
                id,
                scores: vec![("general".to_string(), Some(row.2))],
                stale: false,
                cost_class: if row.6 {
                    CostClass::Free
                } else {
                    CostClass::Metered
                },
                request_cost: None,
                seconds_per_task: None,
                priority: 0.0,
                qualified_unknown_mechanical: false,
                reserve: false,
            })
            .collect();

        let request = Request {
            enabled: true,
            class,
            required_scores: required.iter().map(|(k, v)| (k.clone(), *v)).collect(),
            primary_dimension: primary,
            band_thresholds: &[55.0, 60.0, 65.0],
            sticky_id: None,
        };
        let order = rank_candidates(&candidates, request.clone());
        if order.is_empty() {
            empty_classes += 1;
        }
        let b0_winner = order
            .first()
            .map(|&i| id_refs[i])
            .unwrap_or("<empty>")
            .to_string();
        let top3: Vec<String> = order
            .iter()
            .take(3)
            .map(|&i| id_refs[i].to_string())
            .collect();

        // B1 admitted set (B0 order preserved).
        let admitted: Vec<AdmittedCandidate<'_>> = order
            .iter()
            .map(|&i| {
                let row = &pool[i];
                AdmittedCandidate {
                    variant: Some(VariantKey {
                        provider: &row.1,
                        model: &row.0,
                        version: "live",
                        effort: "default",
                        context_band: "std",
                        protocol: "chat",
                    }),
                    reserve: false,
                    band: candidates[i].band(&request),
                    cost_class: candidates[i].cost_class,
                    request_cost: None,
                    seconds_per_task: None,
                    sticky: false,
                }
            })
            .collect();

        let policy_weights: BTreeMap<&str, SkillWeight<'_>> = BTreeMap::from([(
            "general",
            SkillWeight {
                weight: 1.0,
                suite: "aa-general",
                source: "artificialanalysis",
            },
        )]);
        let policy = B1Policy {
            weights: policy_weights,
            min_distinct_tasks: 2,
        };
        let demand = crate::task_class::TaskDemand {
            primary_dimension: primary.map(|s| s.to_string()),
            scores: required.iter().cloned().collect(),
            reasoning: false,
            tools: false,
            vision: false,
        };

        // Pass 1: live profile store is empty (no BinaryEvidence rows in prod DB).
        let b1_empty = rank_candidates_b1(&admitted, &demand, Some(&policy), &BTreeMap::new());
        let b1_empty_winner = b1_empty
            .order
            .first()
            .map(|&i| id_refs[order[i]])
            .unwrap_or("<empty>")
            .to_string();

        // Pass 2: synthetic evidence proportional to AA score (mechanism demo).
        let mut profiles: BTreeMap<ProfileKey<'_>, BinaryEvidence> = BTreeMap::new();
        for (pos, &b0i) in order.iter().enumerate() {
            let row = &pool[b0i];
            let successes = ((row.2 / 100.0) * 9.0).round() as u32;
            profiles.insert(
                ProfileKey {
                    variant: admitted[pos].variant.unwrap(),
                    category: "general",
                    suite: "aa-general",
                    source: "artificialanalysis",
                },
                BinaryEvidence {
                    successes: successes.min(9),
                    valid: 10,
                    distinct_tasks: 3,
                    stale: false,
                },
            );
        }
        let b1_syn = rank_candidates_b1(&admitted, &demand, Some(&policy), &profiles);
        let b1_syn_winner = b1_syn
            .order
            .first()
            .map(|&i| id_refs[order[i]])
            .unwrap_or("<empty>")
            .to_string();
        let changed = b1_syn_winner != b0_winner;
        if changed {
            changed_syn += 1;
        }

        lines.push(format!(
            "{}\t{}\t{}\t{}\t{}\t{}",
            class_name,
            b0_winner,
            b1_empty_winner,
            b1_syn_winner,
            top3.join("|"),
            changed
        ));
    }

    let summary = format!(
        "LIVE CATALOG REPLAY: pool={} routes, classes={}, empty_b0={}, b1_synthetic_changed={}",
        pool.len(),
        classes.len(),
        empty_classes,
        changed_syn
    );
    println!("{summary}");
    for line in &lines {
        println!("{line}");
    }
    if let Some(path) = out_path {
        std::fs::write(path, lines.join("\n") + "\n").expect("write replay out");
    }
}

#[test]
fn task_class_accuracy_probe() {
    // Samples mirror real owner-repo prompts; expected = intended class.
    let samples: Vec<(&str, &str, &[&str], bool)> = vec![
        (
            "Переименуй переменную count в total во всех файлах проекта",
            "mechanical",
            &[],
            false,
        ),
        (
            "Запусти cargo test и покажи результат",
            "test",
            &["bash"],
            false,
        ),
        (
            "Исправь панировку: thread 'main' panicked at src/routing.rs:120",
            "debug",
            &[],
            false,
        ),
        (
            "Спроектируй архитектуру микросервиса маршрутизации",
            "design",
            &[],
            false,
        ),
        ("Сделай ревью патча и укажи дефекты", "review", &[], false),
        (
            "Посмотри скриншот ошибки и опиши, что сломано",
            "vision",
            &[],
            true,
        ),
        (
            "Прочитай лог и верни поле status как JSON",
            "io",
            &[],
            false,
        ),
        (
            "Отредактируй функцию парсинга, добавь обработку ошибки",
            "edit",
            &[],
            false,
        ),
        ("Привет! Как дела?", "general", &[], false),
        (
            "Напиши функцию быстрой сортировки на Rust",
            "general",
            &[],
            false,
        ),
        (
            "Проверь, компилируется ли проект после правок",
            "test",
            &["bash"],
            false,
        ),
        (
            "Почему тест падает с ошибкой assertion left right?",
            "debug",
            &[],
            false,
        ),
    ];

    let total = samples.len();
    let mut ok = 0usize;
    let mut rows = vec!["prompt\texpected\tactual\tsource\tok".to_string()];
    for (prompt, expected, tools, images) in &samples {
        let inspection = RequestInspection {
            estimated_tokens: 300,
            has_tools: !tools.is_empty(),
            has_images: *images,
            stage: AgentStage::Planning,
        };
        let result = classify_routing_task(None, None, Some(*prompt), &inspection);
        let actual = result.class.as_str();
        let is_ok = actual == *expected;
        if is_ok {
            ok += 1;
        }
        rows.push(format!(
            "{}\t{}\t{}\t{:?}\t{}",
            prompt.chars().take(48).collect::<String>(),
            expected,
            actual,
            result.source,
            is_ok
        ));
    }
    println!("TASK-CLASS ACCURACY: {}/{} matched", ok, total);
    for row in &rows {
        println!("{row}");
    }
}

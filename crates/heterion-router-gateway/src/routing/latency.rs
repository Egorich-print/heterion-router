// Include at routing.rs module scope; see latency.md.
#[cfg(test)]
mod w3_latency {
    use crate::backend::EchoBackend;
    use crate::free_routes::{ConnectionScope, FreeEvidence, FreeGate, ModelScope};
    use crate::routing::*;
    use heterion_router_db::repos::ModelCapabilityRow;
    use serde_json::json;
    use std::{hint::black_box, sync::Barrier, thread};

    const WARMUP: usize = 500;
    const SAMPLES: usize = 10_000;
    const PROVIDER: &str = "fixture-w3";

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Mode {
        Off,
        Shadow,
        Apply,
    }

    #[test]
    #[ignore = "P0.4: manual offline release benchmark"]
    fn p04_latency() {
        run(false);
    }

    #[test]
    fn p04_heads() {
        run(true);
    }

    fn run(check_only: bool) {
        use auto_intelligence::{B1Policy, BinaryEvidence, ProfileKey, SkillWeight, VariantKey};
        let policy = |suite| B1Policy {
            weights: [(
                "general",
                SkillWeight {
                    weight: 1.0,
                    suite,
                    source: "synthetic",
                },
            )]
            .into(),
            min_distinct_tasks: 2,
        };
        let mut evidence = AutoSelectionEvidence {
            policies: [
                (TaskClass::Io, policy("lookup")),
                (TaskClass::Design, policy("design")),
            ]
            .into(),
            variants: |_, provider, model| {
                (provider == PROVIDER && matches!(model, "fixture-w3-0000" | "fixture-w3-0001"))
                    .then(|| VariantKey {
                        provider: PROVIDER,
                        model: if model.ends_with('0') {
                            "fixture-w3-0000"
                        } else {
                            "fixture-w3-0001"
                        },
                        version: "v1",
                        effort: "default",
                        context_band: "short",
                        protocol: "chat",
                    })
            },
            profiles: Default::default(),
        };
        for (i, model) in ["fixture-w3-0000", "fixture-w3-0001"]
            .into_iter()
            .enumerate()
        {
            for (j, suite) in ["lookup", "design"].into_iter().enumerate() {
                let variant = VariantKey {
                    provider: PROVIDER,
                    model,
                    version: "v1",
                    effort: "default",
                    context_band: "short",
                    protocol: "chat",
                };
                evidence.profiles.insert(
                    ProfileKey {
                        variant,
                        category: "general",
                        suite,
                        source: "synthetic",
                    },
                    BinaryEvidence {
                        successes: if i == j { 10 } else { 0 },
                        valid: 10,
                        distinct_tasks: 10,
                        stale: false,
                    },
                );
            }
        }
        let evidence = Arc::new(evidence);
        let complete = bench(check_only, |mode, router| {
            Some(router.with_auto_selection(match mode {
                Mode::Off => AutoSelectionMode::Off,
                Mode::Shadow => AutoSelectionMode::Shadow(evidence.clone()),
                Mode::Apply => AutoSelectionMode::Apply(evidence.clone()),
            }))
        });
        assert!(
            complete,
            "P0.4 HOLD: missing W3 mode factory or selection p95 >= 5 ms"
        );
    }

    fn bench(
        check_only: bool,
        mut make: impl FnMut(Mode, RoutingBackend) -> Option<RoutingBackend>,
    ) -> bool {
        assert!(std::env::var_os("HETERION_ROUTER_TASK_DEMAND_PATH").is_none());
        let requests = [
            request("io", "Find the symbol Widget"),
            request("design", "Design the concurrent architecture"),
        ];
        assert!(requests[0].tools.is_some());
        assert_eq!(requests[0].tools, requests[1].tools);
        let mut complete = true;
        for mode in [Mode::Off, Mode::Shadow, Mode::Apply] {
            for size in [150, 2_000] {
                let Some(router) = make(mode, fixture(size)) else {
                    println!("HOLD selection mode={mode:?} pool={size}: W3 mode not wired");
                    complete = false;
                    continue;
                };
                assert_eq!(router.auto_pool().len(), size);
                let now = Instant::now();
                let heads = requests.each_ref().map(|request| {
                    let (rows, _) = router.auto_selection(request, now);
                    assert_eq!(rows.len(), size);
                    assert!(rows.iter().filter(|row| row.excluded.is_empty()).count() >= 2);
                    assert_eq!(rows[0].provider, PROVIDER);
                    assert!(rows[0].excluded.is_empty());
                    rows[0].model.clone()
                });
                if mode == Mode::Apply {
                    assert_ne!(heads[0], heads[1], "same tools, different task profiles");
                }
                if check_only {
                    continue;
                }
                for workers in [1, 8] {
                    let times = measure(workers, |i| {
                        // Each worker alternates, even when the stride is eight.
                        let task = (i / workers + i % workers) % requests.len();
                        router.auto_selection(&requests[task], now)
                    });
                    let label = format!("selection mode={mode:?} pool={size} threads={workers}");
                    if report(&label, times) >= Duration::from_millis(5) {
                        println!("HOLD {label}: p95 >= 5 ms");
                        complete = false;
                    }
                }
            }
        }

        if check_only {
            return complete;
        }
        // JsonBody's typed deserialization, from prepared bytes; no HTTP body read.
        for ktokens in [8, 128] {
            let text = " fixtures".repeat(ktokens * 1024 * 4 / " fixtures".len());
            let bytes = serde_json::to_vec(&json!({
                "model": "auto", "seed": 1217,
                "messages": [{"role": "user", "content": text}],
                "tools": requests[0].tools,
            }))
            .unwrap();
            let parse = |_| serde_json::from_slice::<ChatCompletionRequest>(&bytes).unwrap();
            let estimated = crate::inspector::inspect_request(&parse(0)).estimated_tokens;
            for workers in [1, 8] {
                let label = format!(
                    "parse approx={ktokens}K_tokens estimated={estimated} bytes={} threads={workers}",
                    bytes.len(),
                );
                report(&label, measure(workers, parse));
            }
        }
        complete
    }

    fn request(class: &str, task: &str) -> ChatCompletionRequest {
        let mut request = serde_json::from_value(json!({
            "model": "auto", "seed": 1217, "metadata": {"task_class": class},
            "messages": [{"role": "user", "content": task}],
            "tools": [{"type": "function", "function": {"name": "fixture_lookup",
                       "parameters": {"type": "object", "properties": {}}}}],
        }))
        .unwrap();

        task_class::stamp_task_class(&mut request, &Default::default());
        request
    }

    fn fixture(size: usize) -> RoutingBackend {
        let backends: HashMap<String, Arc<dyn ChatBackend>> = HashMap::from([(
            PROVIDER.into(),
            Arc::new(EchoBackend) as Arc<dyn ChatBackend>,
        )]);
        let mut router = RoutingBackend::new(backends, Router::new(vec![], vec![]))
            .with_intelligence_routing(true)
            .with_rotation(false)
            .with_auto_provider_override(false, &[]);
        // auto_pool needs a registry to include the catalogue tail. No registry
        // executor is instantiated; only synthetic snapshot rows have a backend.
        router.registry = Some(Arc::new(ProviderRegistry::load()));
        let fixed = router.auto_pool().len();
        let models: Vec<_> = (0..size.checked_sub(fixed).expect("fixed pool too large"))
            .map(|i| format!("fixture-w3-{i:04}"))
            .collect();
        let catalog = Arc::new(crate::catalog::CatalogState::new());
        catalog.publish(HashMap::from([(PROVIDER.into(), models.clone())]));
        let caps: Vec<_> = models
            .iter()
            .map(|model| ModelCapabilityRow {
                provider: PROVIDER.into(),
                model_id: model.clone(),
                tool_call: Some(true),
                reasoning: Some(true),
                attachment: Some(false),
                limit_context: Some(262_144),
                limit_output: None,
                family: None,
                real_context: None,
                tier: None,
            })
            .collect();
        let db = Db::open_in_memory().unwrap();
        db.migrate().unwrap();
        {
            let guard = db.connection();
            let mut insert = guard
                .prepare(
                    "INSERT INTO model_intelligence
                 (provider, model_id, dimension, score, as_of, source, source_url)
                 VALUES (?1, ?2, ?3, ?4, date('now'), 'w3-fixture', 'https://fixture.invalid')",
                )
                .unwrap();
            for model in &models {
                let (general, coding) = (56, 56);
                for (dimension, score) in [("general", general), ("coding", coding)] {
                    insert
                        .execute(rusqlite::params![PROVIDER, model, dimension, score])
                        .unwrap();
                }
            }
        }
        router.attach_intelligence(Arc::new(crate::intelligence::IntelligenceStore::load(&db)));
        // The detached in-memory DB is only for loading the synthetic ratings.
        let ids = Box::leak(
            models
                .into_iter()
                .map(|m| &*Box::leak(m.into_boxed_str()))
                .collect::<Vec<&'static str>>()
                .into_boxed_slice(),
        );
        router
            .with_catalog_state(catalog)
            .with_capabilities(Arc::new(CapabilityStore::from_rows(&caps)))
            .with_free_gate(FreeGate::with_evidence(vec![FreeEvidence {
                provider: PROVIDER,
                models: ModelScope::Only(ids),
                connections: ConnectionScope::FreePool,
                source: "synthetic P0.4 fixture only",
                expires_unix: None,
            }]))
    }

    fn measure<T>(workers: usize, work: impl Fn(usize) -> T + Sync) -> Vec<Duration> {
        let barrier = Barrier::new(workers);
        thread::scope(|scope| {
            let handles: Vec<_> = (0..workers)
                .map(|worker| {
                    let (barrier, work) = (&barrier, &work);
                    scope.spawn(move || {
                        let mut times = Vec::with_capacity(SAMPLES.div_ceil(workers));
                        barrier.wait();
                        for i in (worker..WARMUP).step_by(workers) {
                            black_box(work(black_box(i)));
                        }
                        barrier.wait();
                        for i in (worker..SAMPLES).step_by(workers) {
                            let start = Instant::now();
                            let output = black_box(work(black_box(i)));
                            times.push(start.elapsed());
                            drop(output);
                        }
                        times
                    })
                })
                .collect();
            handles
                .into_iter()
                .flat_map(|handle| handle.join().unwrap())
                .collect()
        })
    }

    fn report(label: &str, mut times: Vec<Duration>) -> Duration {
        assert_eq!(times.len(), SAMPLES);
        times.sort_unstable();
        let [p50, p95, p99] = [50usize, 95, 99].map(|p| times[(p * times.len()).div_ceil(100) - 1]);
        println!(
            "{label} n={} p50={p50:?} p95={p95:?} p99={p99:?}",
            times.len()
        );
        p95
    }
}

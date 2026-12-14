use super::*;
use crate::protocol::summary::StreamReport;
use rsim_core::scheduler::{BoundedFinalization, BoundedVariant};

fn bounded() -> JsonValue {
    let mut req = request();
    req["carriedEpisodes"] = json!([]);
    req["requiredCapabilities"].as_array_mut().unwrap().extend([json!("compact-summary/v1"), json!("bounded-summary/v1")]);
    req
}

#[tokio::test]
async fn reject_ambiguous_or_oversized_requests_before_claiming() {
    let state = test_state();
    let req = bounded();
    for missing in ["bound-stream/v1", "compact-summary/v1", "execution-contract/v1"] {
        let mut bad = req.clone();
        bad["requiredCapabilities"].as_array_mut().unwrap().retain(|cap| cap != missing);
        if missing == "bound-stream/v1" {
            bad["expectedEngineVersion"] = JsonValue::Null;
            bad["attemptId"] = JsonValue::Null;
        }
        assert_eq!(start(&state, &bad).await.status(), StatusCode::BAD_REQUEST);
    }
    let carried = frames(start(&test_state(), &request()).await).await[1]["episode"].clone();
    let variants: Vec<_> = (0..65)
        .map(|i| {
            let mut v = req["spec"]["variants"][0].clone();
            v["id"] = json!(format!("v{i}"));
            v["is_baseline"] = json!(i == 0);
            v
        })
        .collect();
    let mut decision = req.clone();
    decision["spec"]["variants"] = json!(&variants[..2]);
    decision["spec"]["decision"] = json!({});
    assert_eq!(start(&state, &decision).await.status(), StatusCode::BAD_REQUEST);
    let mut ambiguous = req.clone();
    ambiguous["spec"]["variants"] = json!(&variants[..2]);
    ambiguous["spec"]["variants"][1]["is_baseline"] = json!(true);
    assert_eq!(start(&state, &ambiguous).await.status(), StatusCode::BAD_REQUEST);
    let mut truncated = req.clone();
    let mut other = req["spec"]["scenarios"][0].clone();
    other["id"] = json!("other");
    truncated["spec"]["scenarios"].as_array_mut().unwrap().push(other);
    truncated["spec"]["max_scenarios"] = json!(1);
    assert_eq!(start(&state, &truncated).await.status(), StatusCode::BAD_REQUEST);
    for (key, val) in [
        (
            "/requiredCapabilities",
            json!(["execution-contract/v1", "bound-stream/v1", "compact-summary/v1", "bounded-summary/v1", "rsim-paired/v1"]),
        ),
        ("/saveSimpacks", json!(true)),
        ("/useCache", json!(true)),
        ("/carriedEpisodes", json!([carried])),
        ("/spec/name", json!("é".repeat(513))),
        ("/spec/variants/0/id", json!("v".repeat(1025))),
        ("/spec/scenarios/0/id", json!("s".repeat(1025))),
        ("/spec/variants", json!(variants)),
        ("/spec/trials", json!(50_001)),
    ] {
        let mut bad = req.clone();
        *bad.pointer_mut(key).unwrap() = val;
        assert_eq!(start(&state, &bad).await.status(), StatusCode::BAD_REQUEST, "{key}");
    }
    assert_eq!(state.total_runs.load(Ordering::Relaxed), 0);
    assert_eq!(state.total_episodes.load(Ordering::Relaxed), 0);
    assert_eq!(frames(start(&state, &req).await).await.last().unwrap()["event"], "run_completed");
}

#[tokio::test]
async fn only_explicit_bounded_mode_removes_nested_analytics() {
    let state = test_state();
    let Json(health) = handle_health(State(state.clone())).await;
    assert!(health["capabilities"].as_array().unwrap().contains(&json!("bounded-summary/v1")));
    let mut req = bounded();
    req["spec"]["scenarios"][0]["id"] = json!("private_scenario");
    req["spec"]["scenarios"][0]["set"] = json!("private_set");
    req["spec"]["variants"][0]["name"] = json!("private_name");
    req["spec"]["variants"][0]["system_prompt"] = json!("private_prompt");
    req["requiredCapabilities"].as_array_mut().unwrap().push(json!("episode-progress/v1"));
    let rows = frames(start(&state, &req).await).await;
    let done = rows.last().unwrap();
    assert_identity(&rows[0], &req);
    assert_identity(done, &req);
    assert_eq!(done["termination"], "completed");
    assert_eq!(done["event"], "run_completed");
    assert!(done["rate_limiter"]["requestsSent"].is_u64());
    assert!(rows.iter().any(|row| row["event"] == "episode_progress"));
    let ep = &rows.iter().find(|row| row["event"] == "episode_completed").unwrap()["episode"];
    assert_eq!(ep["scenarioId"], "private_scenario");
    assert!(ep["messages"].as_array().unwrap().len() > 1);
    let report = &done["report"];
    assert_eq!(report["summary_mode"], "bounded-summary/v1");
    assert_eq!(report["run_id"], req["runId"]);
    assert_eq!(report["spec_name"], req["spec"]["name"]);
    assert_eq!(report["planned_episodes"], 1);
    assert_eq!(report["completed_episodes"], 1);
    assert_eq!(report["pruned_episodes"], 0);
    assert_eq!(report["cache_hits"], 0);
    assert!(report["finalization_ms"].as_u64().unwrap() <= report["wall_ms"].as_u64().unwrap());
    assert_eq!(report["total_cost_usd"], ep["metrics"]["targetCostUsd"]);
    assert_eq!(report["total_cost_usd"], report["variants"][0]["total_cost_usd"]);
    for field in ["agent_llm_ms", "tool_exec_ms", "grading_ms", "wall_ms", "total_input_tokens", "total_output_tokens"] {
        assert!(report[field].is_u64(), "{field}");
    }
    for field in ["simulator_ms", "sets", "warnings", "scenario_results", "cell_telemetry", "forecast_backtest", "run_dir"] {
        assert!(report.get(field).is_none(), "{field}");
    }
    assert!(!done.to_string().contains("private_"));
    assert!(!done.to_string().contains("ORD-100"));
    for mode in ["full", "compact", "unbound"] {
        let mut req = request();
        if mode == "compact" {
            req["requiredCapabilities"].as_array_mut().unwrap().push(json!("compact-summary/v1"));
        } else if mode == "unbound" {
            req = hosted_request_json();
            req["executionContractDigest"] = JsonValue::Null;
            req["requiredCapabilities"] = json!([]);
        }
        let legacy = frames(start(&state, &req).await).await;
        let report = &legacy.last().unwrap()["report"];
        assert!(report.get("summary_mode").is_none());
        assert!(report.get("finalization_ms").is_none());
        assert_eq!(report.get("scenario_results").is_some(), mode == "full");
        assert_eq!(report["cell_telemetry"].as_array().unwrap().len(), 1);
        assert!(report["forecast_backtest"].is_object());
    }
}

#[tokio::test]
async fn preserves_pruning_reasons_and_distinguishes_ungraded_results() {
    let state = test_state();
    let mut req = bounded();
    req["spec"]["strategy"] = json!("halving");
    req["spec"]["trials"] = json!(2);
    for id in ["a", "b", "c"] {
        let mut v = req["spec"]["variants"][0].clone();
        v["id"] = json!(id);
        v["is_baseline"] = json!(false);
        req["spec"]["variants"].as_array_mut().unwrap().push(v);
    }
    let rows = frames(start(&state, &req).await).await;
    let report = &rows.last().unwrap()["report"];
    assert_eq!(report["strategy"], "halving");
    assert_eq!(report["planned_episodes"], 8);
    assert_eq!(report["completed_episodes"], 6);
    assert_eq!(report["pruned_episodes"], 2);
    let variants = report["variants"].as_array().unwrap();
    assert_eq!(variants.len(), 4);
    for v in variants {
        assert_eq!(v["planned"], 2);
        assert_eq!(v["ungraded"], 0);
        assert_eq!(v["is_baseline"], v["variant_id"] == "baseline");
        let spent: f64 = rows
            .iter()
            .filter(|row| row["episode"]["variantId"] == v["variant_id"])
            .map(|row| row["episode"]["metrics"]["targetCostUsd"].as_f64().unwrap())
            .sum();
        assert!((v["total_cost_usd"].as_f64().unwrap() - spent).abs() < 1e-9);
        if v["pruned"] == true {
            assert_eq!(v["completed"], 1);
            assert_eq!(v["pruned_episodes"], 1);
            assert!(v["prune_reason"].as_str().unwrap().starts_with("halving round 1 cut"));
            assert!(v["prune_reason"].as_str().unwrap().contains("search-only heuristic"));
        } else {
            assert_eq!(v["completed"], 2);
            assert!(v.get("pruned_episodes").is_none());
            assert!(v["prune_reason"].is_null());
        }
        assert!(v.get("pruned_cost_savings_usd").is_none());
    }
    let mut req = bounded();
    req["spec"]["scenarios"][0]["assertions"] = json!([]);
    let rows = frames(start(&state, &req).await).await;
    let report = &rows.last().unwrap()["report"];
    assert_eq!(report["completed_episodes"], 1);
    assert_eq!(report["variants"][0]["completed"], 0);
    assert_eq!(report["variants"][0]["ungraded"], 1);
}

#[tokio::test]
async fn bounded_early_stop_matches_compact_with_partial_grading() {
    let mut req = bounded();
    req["spec"]["strategy"] = json!("early_stop");
    req["spec"]["trials"] = json!(2);
    req["spec"]["llm"]["rules"] = json!([{"system_contains":"approved","reply":"yes"},{"reply":"no"}]);
    let mut candidate = req["spec"]["variants"][0].clone();
    candidate["id"] = json!("candidate");
    candidate["is_baseline"] = json!(false);
    req["spec"]["variants"][0]["system_prompt"] = json!("approved");
    req["spec"]["variants"].as_array_mut().unwrap().push(candidate);
    req["spec"]["scenarios"] = json!(
        (0..9)
            .map(|i| {
                let mut s = req["spec"]["scenarios"][0].clone();
                s["id"] = json!(format!("s{i}"));
                s["assertions"] = if i < 8 { json!([{"kind":"reply_contains","substring":"yes"}]) } else { json!([]) };
                s
            })
            .collect::<Vec<_>>()
    );
    let concise = frames(start(&test_state(), &req).await).await;
    req["requiredCapabilities"].as_array_mut().unwrap().retain(|cap| cap != "bounded-summary/v1");
    let detailed = frames(start(&test_state(), &req).await).await;
    let report = &concise.last().unwrap()["report"];
    let reference = &detailed.last().unwrap()["report"];
    for r in [report, reference] {
        assert_eq!((r["completed_episodes"].as_u64(), r["pruned_episodes"].as_u64()), (Some(27), Some(9)));
        assert_eq!(r["variants"][0]["completed"], 16);
        assert_eq!(r["variants"][0]["ungraded"], 2);
        assert_eq!(r["variants"][1]["completed"], 8);
        assert_eq!(r["variants"][1]["ungraded"], 1);
        let reason = r["variants"][1]["prune_reason"].as_str().unwrap();
        assert!(reason.contains("search-only") && reason.contains("across 8 clusters"), "{reason}");
        assert_eq!(r["variants"][1]["pruned_episodes"], 9);
        assert_eq!(r["search_only"], true);
    }
    for i in 0..2 {
        let got = &report["variants"][i];
        let expected = &reference["variants"][i];
        for field in
            ["variant_id", "is_baseline", "planned", "completed", "ungraded", "pruned", "prune_reason", "pruned_episodes", "total_cost_usd"]
        {
            assert_eq!(got[field], expected[field], "{field}");
        }
    }
}

#[tokio::test]
async fn failures_do_not_echo_inputs_and_cancellation_keeps_the_binding() {
    let state = test_state();
    let mut req = bounded();
    req["spec"]["world"]["schema_sql"] = json!("private_invalid_sql");
    let rows = frames(start(&state, &req).await).await;
    let error = rows.last().unwrap();
    assert_identity(error, &req);
    assert_eq!(error["event"], "run_error");
    assert_eq!(error["message"], "Simulation execution failed.");

    let req = bounded();
    let response = start(&state, &req).await;
    assert_eq!(cancel(&state, &req).await["cancelled"], true);
    let rows = frames(response).await;
    let done = rows.last().unwrap();
    assert_identity(done, &req);
    assert_eq!(done["termination"], "cancelled");
    assert_eq!(done["report"]["summary_mode"], "bounded-summary/v1");
    assert_eq!(done["report"]["completed_episodes"], rows.iter().filter(|r| r["event"] == "episode_completed").count());
}

// Expand one actual compact report, not the inference workload. Measure both complete encoded NDJSON frames, including the newline.
#[tokio::test]
async fn serialized_terminals_stay_small_at_large_replay_widths() {
    let mut req = request();
    req["requiredCapabilities"].as_array_mut().unwrap().push(json!("compact-summary/v1"));
    let rows = frames(start(&test_state(), &req).await).await;
    let template: RsimStreamEvent = serde_json::from_value(rows.last().unwrap().clone()).unwrap();
    for (width, scenarios) in [(24, 2_000), (5, 10_000)] {
        let mut event = template.clone();
        let RsimStreamEvent::RunCompleted { report: StreamReport::Detailed(r), .. } = &mut event else { panic!() };
        let cells = width * scenarios;
        let scenario_multiplier = f64::from(u32::try_from(scenarios).unwrap());
        let cell_multiplier = u32::try_from(cells).unwrap();
        let cell = r.cell_telemetry.pop().unwrap();
        let forecast = r.forecast_backtest.as_mut().unwrap();
        let sample = forecast.cells.pop().unwrap();
        let variant = r.variants.pop().unwrap();
        for v in 0..width {
            let variant_id = format!("v{v:02}");
            r.variants.push(rsim_core::stats::VariantComparison {
                variant_id: variant_id.clone(),
                is_baseline: v == 0,
                planned: scenarios,
                completed: scenarios,
                total_cost_usd: variant.total_cost_usd * scenario_multiplier,
                ..variant.clone()
            });
            for s in 0..scenarios {
                let scenario_id = format!("s{s:05}");
                r.cell_telemetry.push(rsim_core::forecast::CellTelemetry {
                    variant_id: variant_id.clone(),
                    scenario_id: scenario_id.clone(),
                    ..cell.clone()
                });
                forecast.cells.push(rsim_core::forecast::CellBacktest { variant_id: variant_id.clone(), scenario_id, ..sample.clone() });
            }
        }
        r.planned_episodes = cells;
        r.completed_episodes = cells;
        r.total_cost_usd *= f64::from(cell_multiplier);
        r.total_input_tokens *= u64::from(cell_multiplier);
        r.total_output_tokens *= u64::from(cell_multiplier);
        r.total_tool_calls *= cells;
        forecast.actual_cost_usd = r.total_cost_usd;
        forecast.cells_unknown = cells;
        assert_eq!(r.cell_telemetry.len(), cells);
        assert_eq!(forecast.cells.len(), cells);
        let old_bytes = encode_ndjson_event(&event).unwrap().len();
        assert!(old_bytes > 16 * 1024 * 1024);
        let RsimStreamEvent::RunCompleted { report: StreamReport::Detailed(r), identity, rate_limiter, termination } = event else {
            panic!()
        };
        let variants = r
            .variants
            .iter()
            .map(|v| BoundedVariant {
                variant_id: v.variant_id.clone(),
                is_baseline: v.is_baseline,
                planned: v.planned,
                completed: v.completed,
                ungraded: v.ungraded,
                pruned: v.pruned,
                prune_reason: v.prune_reason.clone(),
                pruned_episodes: v.pruned_episodes,
                total_cost_usd: v.total_cost_usd,
            })
            .collect();
        let closing_at = Instant::now().checked_sub(Duration::from_millis(20)).expect("test clock supports the lookback");
        let facts = BoundedFinalization {
            started_at: closing_at.checked_sub(Duration::from_millis(30)).expect("test clock supports the lookback"),
            closing_at,
            variants,
        };
        let report = SummaryMode::Bounded.project(*r, Some(facts)).unwrap();
        let bounded = RsimStreamEvent::RunCompleted { report, identity, rate_limiter, termination };
        let frame = encode_ndjson_event(&bounded).unwrap();
        println!("{width} × {scenarios}: compact {old_bytes} bytes, bounded {} bytes", frame.len());
        assert!(frame.len() < 8192);
        let value: JsonValue = serde_json::from_str(&frame).unwrap();
        assert_eq!(value["report"]["completed_episodes"], cells);
        assert!(value["report"]["wall_ms"].as_u64().unwrap() >= 50);
        assert!(value["report"]["finalization_ms"].as_u64().unwrap() >= 20);
        assert_eq!(value["report"]["variants"].as_array().unwrap().len(), width);
    }
}

#[tokio::test]
async fn maximal_json_escaping_fits_the_terminal_limit() {
    let mut req = bounded();
    req["runId"] = json!("\0".repeat(128));
    req["spec"]["name"] = json!("\0".repeat(1024));
    let mut variants = Vec::new();
    for v in 0..64 {
        let mut variant = req["spec"]["variants"][0].clone();
        variant["id"] = json!(format!("{}{v:02}", "\0".repeat(1022)));
        variant["is_baseline"] = json!(v == 0);
        variants.push(variant);
    }
    req["spec"]["variants"] = json!(variants);
    let mut body = start(&test_state(), &req).await.into_body().into_data_stream();
    let mut completed = false;
    while let Some(chunk) = body.next().await {
        let chunk = chunk.unwrap();
        let row: JsonValue = serde_json::from_slice(&chunk).unwrap();
        if row["event"] == "run_completed" {
            assert_identity(&row, &req);
            assert_eq!(row["report"]["completed_episodes"], 64);
            assert!(chunk.len() <= 1024 * 1024);
            println!("Maximal escaped names: {} bytes", chunk.len());
            completed = true;
        }
    }
    assert!(completed);
}

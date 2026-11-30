//! Exercise the real HTTP boundary on every serve startup path. The two
//! runtimes share a kind, so readiness cannot accidentally count kinds.

use super::*;

#[test]
fn first_pass_is_reported_on_fresh_resumed_warm_and_metadata_only_starts() {
    for mode in ["fresh", "resumed", "warm", "metadata-only"] {
        let bench = Bench::new();
        if matches!(mode, "resumed" | "warm") {
            assert_success(&bench.serve_once(&[]));
        }
        if mode == "resumed" {
            bench.stage_cold_generation(true);
        }
        let flags: &[&str] = if mode == "metadata-only" {
            &["--stop-after-meta"]
        } else {
            &[]
        };
        let (_child, origin) = spawn_serve_with_flags(&bench, flags);
        let deadline = Instant::now() + Duration::from_secs(30);
        let first = loop {
            let status = http_get(&origin, "/api/status");
            let stamp = &status["daemon"]["ingest"]["metadata_ready_at"];
            if stamp.is_i64() {
                break status;
            }
            assert_eq!(
                status["daemon"]["ingest"].get("metadata_ready_at"),
                Some(&serde_json::Value::Null),
                "{mode}: the pending stamp must be present: {status}"
            );
            assert!(
                Instant::now() < deadline,
                "{mode}: first pass timed out: {status}"
            );
            std::thread::sleep(Duration::from_millis(20));
        };
        let stamp = first["daemon"]["ingest"]["metadata_ready_at"]
            .as_i64()
            .unwrap();
        assert!(
            stamp >= first["daemon"]["started_at"].as_i64().unwrap(),
            "{mode}: {first}"
        );
        assert_eq!(
            first["daemon"]["ingest"]["runtimes"]
                .as_array()
                .unwrap()
                .len(),
            2
        );

        // Both runtime catalogs are already public when the stamp is seen.
        let runtimes = http_get(&origin, "/api/runtimes");
        let rows = runtimes["runtimes"].as_array().unwrap();
        assert!(
            rows.iter().any(|row| row["id"] == bench.native_id()),
            "{mode}: {runtimes}"
        );
        assert!(
            rows.iter().any(|row| row["id"] == bench.kim_id()),
            "{mode}: {runtimes}"
        );
        let sessions = http_get(&origin, "/api/sessions");
        let rows = sessions["sessions"].as_array().unwrap();
        assert!(
            rows.iter()
                .any(|row| row["runtime_id"] == bench.native_id()),
            "{mode}: {sessions}"
        );
        assert!(
            rows.iter().any(|row| row["runtime_id"] == bench.kim_id()),
            "{mode}: {sessions}"
        );

        // The original observation survives publication/live catch-up; audit
        // mode stays at metadata_ready without making transcripts ready.
        let final_phase = if mode == "metadata-only" {
            "metadata_ready"
        } else {
            "live"
        };
        loop {
            let status = http_get(&origin, "/api/status");
            assert_eq!(
                status["daemon"]["ingest"]["metadata_ready_at"], stamp,
                "{mode}: {status}"
            );
            if status["daemon"]["ingest"]["phase"] == final_phase {
                assert_eq!(
                    status["canonical_ready"],
                    mode != "metadata-only",
                    "{mode}: {status}"
                );
                break;
            }
            assert!(
                Instant::now() < deadline,
                "{mode}: final phase timed out: {status}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// `count` more conversations in the native root, one prompt each and none
/// with a subagent, so that taking the inventory is a pass of its own.
fn add_conversations(bench: &Bench, count: usize) {
    let project = bench.home.join(".claude/projects/-w-many");
    std::fs::create_dir_all(&project).unwrap();
    for index in 0..count {
        let session = format!("00000000-0000-4000-8000-{index:012}");
        let line = serde_json::json!({
            "type": "user", "sessionId": session, "uuid": format!("{session}-u"),
            "parentUuid": null, "isSidechain": false, "userType": "external",
            "timestamp": "2026-05-01T00:00:00.000Z", "cwd": "/w/many",
            "gitBranch": "main", "version": "2.1.241",
            "message": {"role": "user", "content": format!("prompt {index}")},
        });
        std::fs::write(
            project.join(format!("{session}.jsonl")),
            format!("{line}\n"),
        )
        .unwrap();
    }
}

/// A warm start's standing projection is whole and readable, so its phase is
/// `live` from its first answer and stays so through its inventory: a
/// returning reader's lists are never veiled as if a first import were
/// running. A host reads `discovering` with no metadata stamp as exactly
/// that. The stamp still marks the end of the inventory.
#[test]
fn a_warm_start_is_live_from_its_first_answer_through_its_inventory() {
    let bench = Bench::new();
    add_conversations(&bench, 1_500);
    assert_success(&bench.serve_once(&[]));

    let (_child, origin) = spawn_serve(&bench);
    let sessions = http_get(&origin, "/api/sessions");
    assert!(
        sessions["sessions"]
            .as_array()
            .is_some_and(|rows| !rows.is_empty()),
        "the standing rows answer at once: {sessions}"
    );
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut answers = 0_usize;
    loop {
        let status = http_get(&origin, "/api/status");
        let ingest = &status["daemon"]["ingest"];
        answers += 1;
        assert_eq!(
            ingest["phase"], "live",
            "answer {answers} of a warm start is not live: {status}"
        );
        if ingest["metadata_ready_at"].is_i64() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the inventory never ended: {status}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

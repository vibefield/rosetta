//! Stamp-only updates on a copied database, including a lost checkpoint CAS.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use rosetta_core::rows::StreamState;
use rosetta_pipeline::progress::ColdProgressObserver;
use rosetta_pipeline::{IngestOptions, PipelineError, SessionFile, StreamReport, stream_backfill};
use rosetta_store::{CommitKind, queries};

use super::{Keeper, Row, Run, World, plain};

fn refresh(
    world: &World,
    run: &mut Run,
    files: &[SessionFile],
    options: &IngestOptions,
) -> Result<StreamReport, PipelineError> {
    stream_backfill(
        &Keeper,
        &world.runtime,
        &world.root,
        &mut run.store,
        files,
        options,
        &run.instrument,
    )
}

#[test]
fn a_copy_batches_unchanged_members_and_flushes_before_a_replacement() {
    let world = World::new();
    let ids: Vec<_> = (0..131).map(|i| format!("s{i:03}")).collect();
    let rows: Vec<Row<'_>> = ids
        .iter()
        .map(|id| (id.as_str(), None, None, "/w", "first"))
        .collect();
    let source = world.shared(&rows);
    let mut run = Run::new();
    let (_, mut files) = run.keeper(&world, &plain()).unwrap();
    files.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));
    assert_eq!(files.len(), 131);
    // No dependence on clock resolution. The first active generation was
    // unclean, and must stay so through both the refresh and the stat gate.
    run.store.conn().execute_batch(
        "UPDATE ingest_cursor SET checkpoint = json_set(checkpoint, '$.snapshot_stamp', 'old');
         UPDATE ingest_cursor SET checkpoint = json_set(checkpoint, '$.generation_clean', json('false'))
         WHERE path = 'agent.db#s000';"
    ).unwrap();
    source
        .execute(
            "UPDATE messages SET body = 'second' WHERE session = 's129'",
            [],
        )
        .unwrap();
    // Written a while ago, not in the last second.
    let written = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
    std::fs::File::options()
        .write(true)
        .open(world.root.join("agent.db"))
        .unwrap()
        .set_modified(written)
        .unwrap();
    let report = refresh(&world, &mut run, &files, &plain()).unwrap();
    // 128 unchanged, one unchanged, one replacement, then one unchanged.
    assert_eq!(report.batches, 4);
    assert_eq!(report.generations_restarted, 1);
    assert_eq!(report.records, 1);
    assert_eq!(report.conflicts, 0);
    let changed: String = run
        .store
        .conn()
        .query_row(
            "SELECT content FROM message WHERE session_id = ?1",
            [world.id("s129")],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(changed, "second");
    let stamp = rosetta_capture::db_stamp(&world.root.join("agent.db"))
        .unwrap()
        .unwrap();
    let matching: usize = run.store.conn().query_row(
        "SELECT count(*) FROM ingest_cursor WHERE json_extract(checkpoint, '$.snapshot_stamp') = ?1
         AND active_generation = CASE path WHEN 'agent.db#s129' THEN 2 ELSE 1 END",
        [stamp.as_str()],
        |row| row.get(0),
    ).unwrap();
    assert_eq!(matching, 131);
    assert_eq!(
        refresh(&world, &mut run, &files, &plain()).unwrap().batches,
        0
    );
    assert_eq!(
        run.identity(&world.id("s000")).0.stream_state,
        StreamState::Streaming
    );
    assert_eq!(
        run.identity(&world.id("s001")).0.stream_state,
        StreamState::Indexed
    );
}

#[derive(Default, Debug)]
struct Progress {
    commits: AtomicUsize,
    credits: Mutex<Vec<(String, usize, u64)>>,
}

impl ColdProgressObserver for Progress {
    fn source_bytes(&self, file: &SessionFile, bytes: u64) {
        self.credits.lock().unwrap().push((
            file.native_session_id.clone(),
            self.commits.load(Ordering::Relaxed),
            bytes,
        ));
    }
    fn reading_finished(&self) {}
}

fn replayed_members() -> (World, Run, Vec<SessionFile>) {
    let world = World::new();
    drop(world.shared(&[
        ("a", None, None, "/w", "one"),
        ("b", None, None, "/w", "two"),
        ("c", None, None, "/w", "three"),
    ]));
    let mut run = Run::new();
    let (_, mut files) = run.keeper(&world, &plain()).unwrap();
    files.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));
    // Replay has revisions but no stamp. Force the middle CAS to update
    // zero rows, rolling the first update back with it.
    run.store
        .conn()
        .execute_batch(
            "UPDATE ingest_cursor SET checkpoint = json_set(checkpoint, '$.snapshot_stamp', NULL);
         CREATE TEMP TRIGGER block_b BEFORE UPDATE OF checkpoint ON ingest_cursor
         WHEN OLD.path = 'agent.db#b' BEGIN SELECT RAISE(IGNORE); END;",
        )
        .unwrap();
    (world, run, files)
}

#[test]
fn a_stale_member_only_withholds_its_own_health_and_replay_credit() {
    let (world, mut run, files) = replayed_members();
    let progress = Arc::new(Progress::default());
    let observer = Arc::clone(&progress);
    run.store.set_commit_observer(Some(Box::new(move |kind| {
        if kind == CommitKind::Apply {
            observer.commits.fetch_add(1, Ordering::Relaxed);
        }
    })));
    let opts = IngestOptions {
        progress: Some(progress.clone()),
        ..plain()
    };
    let report = refresh(&world, &mut run, &files, &opts).unwrap();
    assert_eq!(
        (report.conflicts, report.batches, report.records),
        (1, 2, 2)
    );
    {
        let credits = progress.credits.lock().unwrap();
        assert_eq!(credits.len(), 2);
        assert_eq!((credits[0].0.as_str(), credits[0].1), ("a", 1));
        assert_eq!((credits[1].0.as_str(), credits[1].1), ("c", 2));
        assert_eq!(credits[0].2 + credits[1].2, report.payload_bytes);
    }
    for native in ["a", "b", "c"] {
        let expected = if native == "b" {
            StreamState::Streaming
        } else {
            StreamState::Indexed
        };
        assert_eq!(run.identity(&world.id(native)).0.stream_state, expected);
    }
    run.store
        .conn()
        .execute_batch("DROP TRIGGER block_b")
        .unwrap();
    let next = refresh(&world, &mut run, &files, &opts).unwrap();
    assert_eq!((next.batches, next.records), (1, 1));
    assert_eq!(progress.credits.lock().unwrap()[2].0, "b");
    assert_eq!(
        run.identity(&world.id("b")).0.stream_state,
        StreamState::Indexed
    );
}

#[test]
fn a_cancelled_retry_stops_between_members() {
    let (world, mut run, files) = replayed_members();
    let cancel = Arc::new(AtomicBool::new(false));
    let stop = Arc::clone(&cancel);
    run.store.set_commit_observer(Some(Box::new(move |kind| {
        if kind == CommitKind::Apply {
            stop.store(true, Ordering::Relaxed);
        }
    })));
    let opts = IngestOptions {
        cancel: Some(cancel),
        ..plain()
    };
    assert!(matches!(
        refresh(&world, &mut run, &files, &opts),
        Err(PipelineError::Cancelled)
    ));
    for file in files {
        let cursor =
            queries::cursor_state(run.store.conn(), &world.runtime.id, &file.relative_path)
                .unwrap()
                .unwrap();
        let checkpoint = rosetta_pipeline::PipeCheckpoint::decode(&cursor.checkpoint).unwrap();
        assert_eq!(
            checkpoint.snapshot_stamp.is_some(),
            file.native_session_id == "a"
        );
    }
}

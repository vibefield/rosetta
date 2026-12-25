//! Read bounded metadata into one unpublished plan. Full admission and
//! dependency-scoped policy checks share these exact adapter/driver semantics.

use super::*;

/// Where one inventory file goes, decided from its stream alone.
enum Entry<'a> {
    /// No stream claims the path (an inventory walked without classes).
    Unclaimed,
    InventoryOnly,
    /// A driver the stream's declared layout cannot carry.
    Misconfigured(&'a StreamSpec, StreamDriver),
    /// A SQLite source, snapshotted and admitted by the ordered merge.
    Database(&'a StreamSpec, StreamDriver),
    /// A transcript or document whose bytes are read on the skim pool.
    Read(&'a StreamSpec, StreamDriver),
}

fn classify<'a>(
    adapter: &dyn AgentAdapter,
    layout: &'a rosetta_adapter_support::GroundTruthDoc,
    file: &rosetta_capture::ScannedFile,
) -> Entry<'a> {
    let Some(stream) = crate::discover::inventory_stream(layout, file) else {
        return Entry::Unclaimed;
    };
    let Some(driver) = adapter.stream_driver(&stream.id) else {
        return Entry::InventoryOnly;
    };
    match driver {
        StreamDriver::JsonLines
            if stream.file_format == FileFormat::Jsonl
                && stream.discipline == FileDiscipline::AppendOnly =>
        {
            Entry::Read(stream, driver)
        }
        StreamDriver::DocumentSnapshot
            if matches!(
                stream.file_format,
                FileFormat::Json | FileFormat::Toml | FileFormat::Markdown | FileFormat::Text
            ) && stream.discipline == FileDiscipline::RewriteInPlace =>
        {
            Entry::Read(stream, driver)
        }
        StreamDriver::SqliteSnapshot
            if stream.file_format == FileFormat::Sqlite
                && stream.discipline == FileDiscipline::Database =>
        {
            Entry::Database(stream, driver)
        }
        _ => Entry::Misconfigured(stream, driver),
    }
}

/// `db` is what the databases answered the pick of a pass that opens only
/// chosen sessions; such a pass reads of a database exactly what it opened
/// then.
#[allow(clippy::too_many_arguments)]
pub(super) fn read_inventory(
    adapter: &dyn AgentAdapter,
    runtime: &RuntimeRow,
    root: &Path,
    inventory: &[rosetta_capture::ScannedFile],
    db: Option<&super::bound_db::DbSelection>,
    opts: &IngestOptions,
    instrument: &Instrument,
    threads: usize,
    report: &mut MetaReport,
    output: &mut MetaOutput,
) -> Result<(), PipelineError> {
    let layout = adapter.layout();
    let entries: Vec<Entry<'_>> = inventory
        .iter()
        .map(|file| classify(adapter, layout, file))
        .collect();
    report.files_matched += entries
        .iter()
        .filter(|entry| !matches!(entry, Entry::Unclaimed))
        .count();
    let reads: Vec<(&rosetta_capture::ScannedFile, &StreamSpec, StreamDriver)> = inventory
        .iter()
        .zip(&entries)
        .filter_map(|(file, entry)| match *entry {
            Entry::Read(stream, driver) => Some((file, stream, driver)),
            _ => None,
        })
        .collect();
    crate::skim::in_order(
        &reads,
        threads,
        |&(file, stream, driver)| {
            crate::skim::read_source(adapter, root, file, stream, driver, opts, instrument)
        },
        |next| -> Result<(), PipelineError> {
            for (file, entry) in inventory.iter().zip(&entries) {
                // A stop ends the pass here, between two sources; the pool
                // stops claiming sources once this returns.
                opts.check_cancelled()?;
                let (stream, driver) = match *entry {
                    Entry::Unclaimed => continue,
                    Entry::InventoryOnly => {
                        report.files_inventory_only += 1;
                        continue;
                    }
                    Entry::Misconfigured(stream, driver) => {
                        return Err(PipelineError::Config(format!(
                            "{} opted stream {} into {:?}, but its layout is {:?}/{:?}",
                            adapter.kind(),
                            stream.id,
                            driver,
                            stream.file_format,
                            stream.discipline
                        )));
                    }
                    Entry::Database(stream, driver) => {
                        // Sidecars (-wal/-shm/-journal) travel with their
                        // database; only the database itself is a source.
                        if rosetta_capture::is_db_sidecar(&file.relative_path) {
                            report.files_inventory_only += 1;
                            continue;
                        }
                        let status = instrument.time(Metric::SkimNanos, || {
                            rosetta_capture::sqlite_file_status(&root.join(&file.relative_path))
                        });
                        let Some(status) = report.tolerate_unreadable(
                            &file.relative_path,
                            status.map_err(Into::into),
                            instrument,
                        )?
                        else {
                            continue;
                        };
                        match status {
                            rosetta_capture::SqliteFileStatus::Missing => {
                                report.files_vanished += 1;
                                instrument.add(Metric::FilesVanished, 1);
                                continue;
                            }
                            rosetta_capture::SqliteFileStatus::NotDatabase => {
                                // Broad database globs also see agent-owned
                                // lock and marker files. Preserve them in the
                                // inventory count, but never manufacture an
                                // empty SQLite source.
                                report.files_inventory_only += 1;
                                continue;
                            }
                            rosetta_capture::SqliteFileStatus::Database => {}
                        }
                        let admitted = admit_database(
                            adapter,
                            runtime,
                            root,
                            stream,
                            driver,
                            &file.relative_path,
                            file.size,
                            file.modified_ms,
                            db,
                            report,
                            output,
                            instrument,
                        );
                        report.tolerate_unreadable(&file.relative_path, admitted, instrument)?;
                        continue;
                    }
                    Entry::Read(stream, driver) => (stream, driver),
                };
                match next()? {
                    crate::skim::Skimmed::Vanished => {
                        report.files_vanished += 1;
                        instrument.add(Metric::FilesVanished, 1);
                    }
                    crate::skim::Skimmed::Unreadable(file) => {
                        report.note_unreadable(file, instrument);
                    }
                    crate::skim::Skimmed::Unfinished => {
                        report.files_skimmed += 1;
                        report.files_unfinished += 1;
                        instrument.add(Metric::FilesUnfinished, 1);
                    }
                    crate::skim::Skimmed::Unidentified => {
                        report.files_skimmed += 1;
                        report.files_unidentified += 1;
                        instrument.add(Metric::FilesUnidentified, 1);
                    }
                    crate::skim::Skimmed::Transcript(skim, cut) => {
                        report.files_skimmed += 1;
                        admit_skim(
                            adapter,
                            runtime,
                            report,
                            output,
                            file,
                            stream,
                            driver,
                            *skim,
                            false,
                            Some(cut),
                            instrument,
                        );
                    }
                    // One physical document may enumerate several native
                    // sessions, each an independently replayable virtual
                    // source (`<document-path>#<native-id>`). A member the
                    // document no longer lists keeps its last projected
                    // generation, like a removed SQLite member and a deleted
                    // JSONL transcript (product decision, 2026-09-24).
                    crate::skim::Skimmed::Document(skims) => {
                        report.files_skimmed += 1;
                        for skim in skims {
                            admit_skim(
                                adapter, runtime, report, output, file, stream, driver, skim, true,
                                None, instrument,
                            );
                        }
                    }
                }
            }
            Ok(())
        },
    )?;

    Ok(())
}

/// Whether `skim`, read of a `stream_id` source, says of its session only
/// what [`AgentAdapter::tells_ownership`] allows.
pub(super) fn keeps_its_promise(
    adapter: &dyn AgentAdapter,
    stream_id: &str,
    skim: &SkimResult,
) -> bool {
    adapter.tells_ownership(stream_id)
        || (skim.cwd.is_none()
            && skim.parent_session_id.is_none()
            && skim.root_session_id.is_none())
}

/// Meta admission for a `SqliteSnapshot` stream: enumerate the database's
/// sessions via the adapter's declared plan and admit each as a VIRTUAL
/// source (`<db-path>#<native-id>`) — its own cursor, its own generation
/// swaps, its own ledger entries, exactly like a file.
///
/// A pass that opens only chosen sessions (`output.take_in`) never copies
/// the database: it reads it in place, a shared database by its bound
/// session statement over exactly the sessions it opened when the pick asked
/// it (`db`), a database of a session's own whole, refused, by its member's
/// own key (`<db-path>#<owner>`), when it lists another session than its
/// name gives ([`super::bound_db::taken_in_rows`]). Every other pass copies
/// it whole, as always.
#[allow(clippy::too_many_arguments)]
fn admit_database(
    adapter: &dyn AgentAdapter,
    runtime: &RuntimeRow,
    root: &Path,
    stream: &rosetta_adapter_support::StreamSpec,
    driver: StreamDriver,
    db_relative: &str,
    size: u64,
    modified_ms: i64,
    db: Option<&super::bound_db::DbSelection>,
    report: &mut MetaReport,
    output: &mut MetaOutput,
    instrument: &Instrument,
) -> Result<(), PipelineError> {
    let Some(plan) = adapter.snapshot_plan(&stream.id) else {
        return Err(PipelineError::Config(format!(
            "{} drives stream {} as SqliteSnapshot but declares no snapshot plan",
            adapter.kind(),
            stream.id
        )));
    };
    let rows = match &output.take_in {
        Some(_) => {
            use super::bound_db::TakenIn;
            // Picked ids come with the databases' answer to the pick. Without
            // it, nothing of the database is read.
            let Some(db) = db else {
                report.files_inventory_only += 1;
                return Ok(());
            };
            match super::bound_db::taken_in_rows(
                adapter,
                root,
                &stream.id,
                db_relative,
                db,
                instrument,
            )? {
                TakenIn::Rows(rows) => rows,
                // A racing writer or vanished db is the stream phase's
                // problem, as for a copy.
                TakenIn::Missing | TakenIn::Busy => {
                    report.files_vanished += 1;
                    instrument.add(Metric::FilesVanished, 1);
                    return Ok(());
                }
                TakenIn::Unread => {
                    // Kept by no answer, because it could give none.
                    if let Some(unreadable) = db.unreadable.get(db_relative) {
                        report.note_unreadable(unreadable.clone(), instrument);
                    } else {
                        report.files_inventory_only += 1;
                    }
                    return Ok(());
                }
                // Read by its name and refused for what it holds, as a
                // transcript whose content names another session is. It is
                // refused by the key its member is rostered by, never by the
                // database's own path: that key is what a later pass holds
                // for it.
                TakenIn::Refused(native) => {
                    report.files_skimmed += 1;
                    instrument.add(Metric::FilesSkimmed, 1);
                    let key = adapter.database_owner(&stream.id, db_relative).map_or_else(
                        || db_relative.to_owned(),
                        |owner| format!("{db_relative}#{owner}"),
                    );
                    output
                        .refused
                        .push((key, ids::session_id(&runtime.id, &native)));
                    return Ok(());
                }
            }
        }
        None => {
            let outcome = instrument.time(Metric::SkimNanos, || {
                rosetta_capture::snapshot_db(&root.join(db_relative))
            })?;
            let snapshot = match outcome {
                rosetta_capture::SnapshotOutcome::Ready(snapshot) => snapshot,
                // A racing writer or vanished db is the stream phase's problem.
                rosetta_capture::SnapshotOutcome::Missing
                | rosetta_capture::SnapshotOutcome::Unstable => {
                    report.files_vanished += 1;
                    instrument.add(Metric::FilesVanished, 1);
                    return Ok(());
                }
            };
            instrument.add(Metric::SqliteCopies, 1);
            // The plan follows the tables of the copy it runs on.
            let plan = adapter
                .snapshot_plan_for_tables(&stream.id, &snapshot.tables()?)
                .unwrap_or(plan);
            snapshot.query_rows(&plan.sessions_sql, None)?
        }
    };
    report.files_skimmed += 1;
    instrument.add(Metric::FilesSkimmed, 1);

    for row in rows {
        let value: serde_json::Value = serde_json::from_str(&row).map_err(|error| {
            PipelineError::Config(format!("sessions_sql row is not an object: {error}"))
        })?;
        let skim = adapter.snapshot_session(&stream.id, &value);
        debug_assert!(keeps_its_promise(adapter, &stream.id, &skim));
        let Some(native) = skim.session_id.clone() else {
            if output.admission.excludes_cwd(skim.cwd.as_deref()) {
                continue;
            }
            report.files_unidentified += 1;
            instrument.add(Metric::FilesUnidentified, 1);
            continue;
        };
        if let Some(selection) = adapter.transcript_selection(&stream.id, &value) {
            output.selections.insert(native.clone(), selection);
        }
        let updated = skim.updated_at.unwrap_or(modified_ms);
        admit_identified(
            runtime,
            output,
            AdmitSource {
                relative_path: format!("{db_relative}#{native}"),
                stream_id: stream.id.clone(),
                file_format: stream.file_format,
                discipline: stream.discipline,
                driver,
                size,
                modified_ms: updated,
                cut: None,
            },
            skim,
            native,
            instrument,
        );
    }

    // A member no longer returned by sessions_sql keeps its last projected
    // generation, exactly as a deleted JSONL transcript keeps its rows: an
    // agent pruning its own store (Hermes 0.21.4 retains 90 days by default)
    // must not erase Rosetta's history (product decision, 2026-09-24). The
    // cursor simply sees no further activity.
    Ok(())
}

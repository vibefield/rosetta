//! Rollout storage naming, pinned to rust-v0.167.2 in ground truth.
//! Pure descriptions only: filesystem and decoder work belong to capture.

use rosetta_adapter_support::NamedPath;
use rosetta_adapter_support::adapter::{
    InputCandidate, InputEncoding, InputSource, TranscriptLocation,
};

pub fn location(path: &str) -> Option<TranscriptLocation> {
    let plain = path.strip_suffix(".zst").unwrap_or(path);
    if !plain.ends_with(".jsonl") {
        return None;
    }
    let name = plain.rsplit('/').next()?;
    let rest = name.strip_prefix("rollout-")?;
    let timestamp = rest.get(..19)?;
    if !timestamp.is_ascii() {
        return None;
    }
    if timestamp.as_bytes().get(4) != Some(&b'-')
        || timestamp.as_bytes().get(7) != Some(&b'-')
        || rest.as_bytes().get(19) != Some(&b'-')
    {
        return None;
    }
    let active = format!(
        "sessions/{}/{}/{}/{}",
        &timestamp[..4],
        &timestamp[5..7],
        &timestamp[8..10],
        name
    );
    let archived = format!("archived_sessions/{name}");
    if plain != active && plain != archived {
        return None;
    }
    let candidates = [
        (&active, InputEncoding::Plain),
        (&archived, InputEncoding::Plain),
        (&active, InputEncoding::Zstd),
        (&archived, InputEncoding::Zstd),
    ]
    .into_iter()
    .map(|(path, encoding)| InputCandidate {
        path: if encoding == InputEncoding::Zstd {
            format!("{path}.zst")
        } else {
            path.clone()
        },
        encoding,
    })
    .collect();
    Some(TranscriptLocation {
        logical_path: active,
        source: InputSource::single(candidates),
    })
}

/// The thread and the source id a rollout's own name carries
/// (`rollout-<time>-<thread>[_<source>].jsonl`), the same for each of its four
/// forms: the source id is the thread where the name carries none.
fn rollout_ids(location: &TranscriptLocation) -> Option<(&str, &str)> {
    let ids = location
        .logical_path
        .rsplit('/')
        .next()?
        .strip_prefix("rollout-")?
        .get(20..)?
        .strip_suffix(".jsonl")?;
    Some(ids.split_once('_').unwrap_or((ids, ids)))
}

/// A rollout's place in its thread's tree, from its name: its own thread,
/// active or archived, plain or compressed. A subagent's rollout names only
/// its own thread; the state database links it to its parent.
pub fn named_path(path: &str) -> Option<NamedPath> {
    let location = location(path)?;
    let (thread, _) = rollout_ids(&location)?;
    (!thread.is_empty()).then(|| NamedPath {
        owner: thread.to_owned(),
        session: Some(thread.to_owned()),
        confirm: false,
    })
}

/// The source id a rollout's own name carries, by which a later rollout
/// names it as the base it continues.
pub fn source_id(path: &str) -> Option<String> {
    let location = location(path)?;
    let (_, source) = rollout_ids(&location)?;
    (!source.is_empty()).then(|| source.to_owned())
}

pub fn header(
    path: &str,
    first: &[u8],
) -> Result<Option<rosetta_adapter_support::transcripts::TranscriptHeader>, String> {
    use rosetta_adapter_support::transcripts::{TranscriptHeader, TranscriptReference};
    let Some(location) = location(path) else {
        return Ok(None);
    };
    let text = std::str::from_utf8(first).map_err(|e| e.to_string())?;
    let crate::raw::ParsedLine::Known(record) =
        crate::raw::parse_line(text).map_err(|e| e.to_string())?
    else {
        return Ok(None);
    };
    let crate::raw::rollout::RolloutPayload::SessionMeta(meta) = record.payload else {
        return Ok(None);
    };
    let (thread, source_id) = rollout_ids(&location).ok_or("invalid rollout filename")?;
    if thread != meta.id {
        return Err("rollout filename and header name different threads".into());
    }
    let base = meta
        .history_base
        .as_ref()
        .filter(|base| !base.is_null())
        .map(|base| {
            Ok::<_, String>(TranscriptReference {
                source_id: base
                    .get("thread_id")
                    .and_then(serde_json::Value::as_str)
                    .ok_or("missing history base rollout id")?
                    .to_owned(),
                end_offset: base
                    .get("end_byte_offset")
                    .and_then(serde_json::Value::as_u64)
                    .ok_or("missing history base offset")?,
                end_ordinal: base
                    .get("end_ordinal_exclusive")
                    .and_then(serde_json::Value::as_u64)
                    .ok_or("missing history base ordinal")?,
            })
        })
        .transpose()?;
    Ok(Some(TranscriptHeader {
        source_id: source_id.to_owned(),
        session_id: meta.id,
        base,
        start_ordinal: record.ordinal.unwrap_or(0),
        paginated: meta.history_mode.as_deref() == Some("paginated"),
    }))
}

/// A copied/relocated CODEX_HOME can retain old absolute SQLite paths. Bind
/// only a recognized managed suffix inside the enrolled root; never read the
/// old absolute location or substitute a different rollout for this thread.
pub fn selection_path(path: &str) -> String {
    if location(path).is_some() {
        return path.to_owned();
    }
    for marker in ["/sessions/", "/archived_sessions/"] {
        if let Some(at) = path.rfind(marker) {
            let relative = &path[at + 1..];
            if location(relative).is_some() {
                return relative.to_owned();
            }
        }
    }
    path.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    const THREAD: &str = "01a036c5-6e18-73f3-8c07-d4430763840b";

    fn forms(name: &str) -> [String; 4] {
        [
            format!("sessions/2026/08/24/{name}"),
            format!("archived_sessions/{name}"),
            format!("sessions/2026/08/24/{name}.zst"),
            format!("archived_sessions/{name}.zst"),
        ]
    }

    #[test]
    fn every_form_of_a_rollout_has_its_threads_name() {
        let name = format!("rollout-2026-08-24T19-35-03-{THREAD}.jsonl");
        let expected = NamedPath {
            owner: THREAD.to_owned(),
            session: Some(THREAD.to_owned()),
            confirm: false,
        };
        for path in forms(&name) {
            assert_eq!(named_path(&path), Some(expected.clone()), "{path}");
            assert_eq!(source_id(&path).as_deref(), Some(THREAD), "{path}");
        }
    }

    #[test]
    fn a_rollout_named_with_a_source_id_is_its_threads_and_carries_that_id() {
        let name = format!("rollout-2026-08-24T19-35-03-{THREAD}_base-7.jsonl");
        for path in forms(&name) {
            let named = named_path(&path).unwrap();
            assert_eq!(named.owner, THREAD, "{path}");
            assert_eq!(named.session.as_deref(), Some(THREAD), "{path}");
            assert_eq!(source_id(&path).as_deref(), Some("base-7"), "{path}");
        }
    }

    #[test]
    fn a_path_that_is_no_managed_rollout_has_no_name() {
        let name = format!("rollout-2026-08-24T19-35-03-{THREAD}.jsonl");
        for path in [
            // A rollout filed under another day than its own name's.
            format!("sessions/2026/08/25/{name}"),
            format!("elsewhere/{name}"),
            format!("sessions/2026/08/24/{name}.gz"),
            "sessions/2026/08/24/rollout-2026-08-24T19-35-03-.jsonl".to_owned(),
            "state_5.sqlite".to_owned(),
            "sessions/2026/08/24/notes.jsonl".to_owned(),
        ] {
            assert_eq!(named_path(&path), None, "{path}");
        }
        assert_eq!(
            source_id("sessions/2026/08/24/rollout-2026-08-24T19-35-03-x_.jsonl"),
            None
        );
    }
}

//! A reload's new selection for a store whose engine runs live: the engine
//! takes it in its live loop, each runner at once
//! ([`rosetta_pipeline::LiveRunner::reselect`]), and answers what each runner
//! found. The engine, its watchers and its writer stay up, so the store is
//! served by its own engine throughout and nothing it holds is read again.
//!
//! A reload asks this only of a store whose runtimes are the same before and
//! after and each of whose runtimes is read by chosen sessions before and
//! after ([`reselectable`]); any other change starts the engine again.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};

use rosetta_pipeline::live::Reselect;
use rosetta_pipeline::{EffectiveSelection, Instrument, LiveRunner, Selections};
use rosetta_server::{DaemonHealth, Hub, RuntimeIdentity};
use rosetta_store::Store;

use crate::engine::absorb_effects;
use crate::serve::update_live_health;
use crate::stores::Record;

/// What each runner of a store found when it took a new selection in: its
/// runtime id, and its [`Reselect`].
pub(crate) type Answer = Result<Vec<(String, Reselect)>, String>;

/// A reload's ask of a running engine: read under `selections` from now on.
pub(crate) struct ReselectRequest {
    pub(crate) selections: Selections,
    pub(crate) reply: mpsc::Sender<Answer>,
    /// Raised when the engine takes the ask out of its inbox, before it reads
    /// what the new selection admits: the reload then answers by its own wait
    /// and leaves the answer to come later.
    pub(crate) taken: Arc<AtomicBool>,
}

/// Where an engine takes the reload's asks.
pub(crate) type Inbox = mpsc::Receiver<ReselectRequest>;

/// The next ask waiting in `inbox`, if any, marked taken.
pub(crate) fn take(inbox: Option<&Inbox>) -> Option<ReselectRequest> {
    let request = inbox.and_then(|inbox| inbox.try_recv().ok())?;
    request.taken.store(true, Ordering::SeqCst);
    Some(request)
}

/// Answer `request`, each runner of `runners` in turn. What a runner admits
/// is published to the hub after it. A runner whose runtime the ask does not
/// name, or whose reselect fails, makes the answer an error, which the reload
/// meets by starting the engine again.
pub(crate) fn answer<'r>(
    request: ReselectRequest,
    runners: impl Iterator<Item = (&'r RuntimeIdentity, &'r mut LiveRunner<'static>)>,
    store: &mut Store,
    instrument: &Instrument,
    health: &DaemonHealth,
    hub: &Hub,
) -> Result<(), String> {
    let mut answers = Vec::new();
    let mut failed = None;
    for (identity, runner) in runners {
        let Some(selection) = request.selections.get(&identity.id) else {
            failed = Some(format!(
                "{}: the new record names no selection for it",
                crate::identity_name(identity)
            ));
            break;
        };
        match runner.reselect(EffectiveSelection::clone(selection), store, instrument) {
            Ok(found) => {
                update_live_health(health, identity, runner);
                answers.push((identity.id.clone(), found));
            }
            Err(error) => {
                failed = Some(format!("{}: {error}", crate::identity_name(identity)));
                break;
            }
        }
        absorb_effects(store, hub)?;
    }
    let _ = request.reply.send(match failed {
        Some(error) => Err(error),
        None => Ok(answers),
    });
    Ok(())
}

/// Whether a reload may hand store `name` its new selection while its engine
/// runs: its sources are the same but for their filters, and every runtime
/// of it is read by chosen sessions under both records (a whole read, a
/// plain one or a new runtime starts the engine again).
pub(crate) fn reselectable(old: &Record, new: &Record, name: &str) -> bool {
    let (Some(before), Some(after)) = (old.store(name), new.store(name)) else {
        return false;
    };
    let same_sources = before.sources.len() == after.sources.len()
        && before.sources.iter().zip(&after.sources).all(|(was, now)| {
            was.kind() == now.kind()
                && was.root == now.root
                && was.walk_root == now.walk_root
                && was.runtime_id == now.runtime_id
                && was.label == now.label
                && was.missing == now.missing
        });
    if !same_sources {
        return false;
    }
    let (was, now) = (old.selections(name), new.selections(name));
    let chosen = |selection: &EffectiveSelection| !selection.is_plain() && !selection.whole_pass();
    was.len() == now.len()
        && now.iter().all(|(runtime, after)| {
            was.get(runtime)
                .is_some_and(|before| chosen(before) && chosen(after))
        })
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    fn record(stores: serde_json::Value) -> Record {
        let text =
            crate::stores::fixture_record(serde_json::json!({ "format": 2, "stores": stores }));
        crate::stores::parse(
            &text,
            Path::new("/r/record.json"),
            &crate::registry(),
            Path::new("/home/u"),
        )
        .unwrap()
    }

    fn alpha(sources: serde_json::Value) -> Record {
        record(serde_json::json!([{ "name": "alpha", "sources": sources }]))
    }

    #[test]
    fn a_store_is_reselected_only_when_it_reads_the_same_runtimes_by_chosen_sessions() {
        use serde_json::json;
        let by = |ids: &[&str]| {
            alpha(
                json!([{ "kind": "claude-code", "root": "/srv/a", "include": { "sessions": ids } }]),
            )
        };
        let whole = alpha(json!([{ "kind": "claude-code", "root": "/srv/a" }]));
        let two = alpha(json!([
            { "kind": "claude-code", "root": "/srv/a", "include": { "sessions": ["n1"] } },
            { "kind": "claude-code", "root": "/srv/b", "include": { "sessions": ["n1"] } },
        ]));
        let cases = [
            ("a session more", by(&["n1"]), by(&["n1", "n2"]), true),
            ("a session fewer", by(&["n1", "n2"]), by(&["n1"]), true),
            ("from none", by(&[]), by(&["n1"]), true),
            ("to the whole root", by(&["n1"]), whole.clone(), false),
            ("from the whole root", whole.clone(), by(&["n1"]), false),
            ("a source more", by(&["n1"]), two.clone(), false),
            ("a source fewer", two, by(&["n1"]), false),
        ];
        for (what, old, new, reselected) in cases {
            assert_eq!(reselectable(&old, &new, "alpha"), reselected, "{what}");
        }
        assert!(!reselectable(&by(&["n1"]), &by(&["n1"]), "beta"));
    }
}

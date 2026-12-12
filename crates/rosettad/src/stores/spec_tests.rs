//! The enrollment record in format 2: its two fixtures, the example's
//! reading, the bounds, the roots, and format 1 read as one store. Roots are
//! absolute strings that need not exist (a missing root is a warning); a test
//! that needs one that exists makes it under a temp directory.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

use rosetta_adapter_support::AgentAdapter;
use rosetta_core::ids;
use rosetta_pipeline::{FilterSet, IngestOptions, Instrument, SelectionFor, Selections};
use serde_json::{Value, json};

use super::*;
use crate::enroll::{Enrollment, resolve_targets};
use crate::stores::{fixture_record, fixture_root};

const VALID: &str = include_str!("../../tests/fixtures/enrollment/format2.valid.json");
const REFUSALS: &str = include_str!("../../tests/fixtures/enrollment/format2.refusals.json");

/// The record's path in every message.
const P: &str = "/p/enrollment.json";
/// The home every fixture is judged with.
const HOME_U: &str = if cfg!(windows) {
    "V:/home/u"
} else {
    "/home/u"
};
/// The example's managed root.
const P1: &str = if cfg!(windows) {
    "V:/srv/agents/p1/claude"
} else {
    "/srv/agents/p1/claude"
};
const HOMES: &str = "/srv/work/homes";
const S1: &str = "11111111-1111-4111-8111-111111111111";
const S2: &str = "22222222-2222-4222-8222-222222222222";
const S3: &str = "33333333-3333-4333-8333-333333333333";
const S4: &str = "44444444-4444-4444-8444-444444444444";
/// A session the example names nowhere.
const OTHER: &str = "55555555-5555-4555-8555-555555555555";

/// Every case of the refusals fixture, in its order: 17 refused, 5 accepted.
const CASES: [&str; 22] = [
    "format-unknown",
    "store-name-grammar",
    "store-name-reserved",
    "store-name-duplicate",
    "store-in-delete",
    "delete-name-grammar",
    "source-kind-unknown",
    "source-root-relative-1",
    "source-root-relative-2",
    "source-root-own",
    "source-root-shared",
    "roots-nest",
    "filter-session-id-1",
    "filter-session-id-2",
    "filter-session-id-3",
    "filter-project-relative",
    "format1-keys",
    "accepted-missing-root",
    "accepted-unknown-fields",
    "accepted-include-null",
    "accepted-include-empty",
    "accepted-store-no-source",
];

fn registry() -> Vec<&'static dyn AgentAdapter> {
    crate::registry()
}

fn parse_at(text: &str, home: &Path) -> Result<Record, String> {
    Record::parse(text, Path::new(P), &registry(), home)
}

fn parse(record: &Value) -> Result<Record, String> {
    parse_at(&fixture_record(record.clone()), Path::new(HOME_U))
}

fn valid() -> String {
    fixture_record(serde_json::from_str(VALID).unwrap())
}

fn refusal(record: &Value) -> String {
    parse(record).expect_err("refused")
}

/// A record of one store, `alpha`, holding `sources`.
fn one_store(sources: Value) -> Value {
    json!({ "format": 2, "stores": [{ "name": "alpha", "sources": sources }] })
}

fn store(name: &str, sources: Value) -> Value {
    json!({ "name": name, "sources": sources })
}

fn record_of(stores: Value) -> Value {
    json!({ "format": 2, "stores": stores })
}

fn filter(projects: &[&str], sessions: &[&str]) -> FilterSet {
    FilterSet {
        projects: CwdExclusions::new(projects.iter().map(|project| (*project).to_owned())).unwrap(),
        sessions: sessions.iter().map(|id| (*id).to_owned()).collect(),
    }
}

/// `store "alpha" source #1 (kind "claude-code", root "~/.claude")`.
fn claude_place(store: &str, number: usize, root: &str) -> String {
    let root = fixture_root(root);
    format!("store {store:?} source #{number} (kind \"claude-code\", root {root:?})")
}

#[test]
fn the_valid_record_parses_into_its_five_stores_in_order() {
    let record = parse_at(&valid(), Path::new(HOME_U)).unwrap();
    assert_eq!(record.format, 2);
    assert_eq!(record.path, Path::new(P));
    assert!(record.format1.is_none());
    let names: Vec<&str> = record
        .stores
        .iter()
        .map(|store| store.name.as_str())
        .collect();
    assert_eq!(names, ["alpha", "beta", "gamma", "delta-g2", "empty"]);
    assert_eq!(record.delete, ["delta"]);
    assert!(record.store("delta").is_none());

    // Both sources over the example's managed root are warned about, once
    // each, and are not refused.
    assert!(
        !Path::new(P1).exists(),
        "the example's root must not exist here"
    );
    assert_eq!(
        record.warnings,
        [
            format!(
                "warning: --enroll {P}: {}: root does not exist yet; its source reads missing",
                claude_place("alpha", 2, P1)
            ),
            format!(
                "warning: --enroll {P}: {}: root does not exist yet; its source reads missing",
                claude_place("beta", 1, P1)
            ),
        ]
    );

    let claude_own = ids::runtime_id("claude-code", "~/.claude");
    let p1 = ids::runtime_id("claude-code", P1);
    let alpha = record.store("alpha").unwrap();
    let own = &alpha.sources[0];
    assert_eq!(own.kind(), "claude-code");
    assert_eq!(own.root, None);
    assert_eq!(own.walk_root, Path::new(HOME_U).join(".claude"));
    assert_eq!(own.runtime_id, claude_own);
    assert_eq!(own.label, None);
    assert!(!own.missing);
    assert_eq!(own.filters.include, Some(filter(&[HOMES], &[S1])));
    assert_eq!(own.filters.exclude, FilterSet::default());
    let managed = &alpha.sources[1];
    assert_eq!(managed.root.as_deref(), Some(P1));
    assert_eq!(managed.walk_root, Path::new(P1));
    assert_eq!(managed.runtime_id, p1);
    assert!(managed.missing);
    assert_eq!(managed.filters.include, Some(filter(&[HOMES], &[])));

    let beta = &record.store("beta").unwrap().sources[0];
    assert_eq!(beta.runtime_id, p1);
    assert_eq!(beta.label.as_deref(), Some("One"));
    assert_eq!(beta.filters.include, None);
    assert_eq!(beta.filters.exclude, filter(&[HOMES], &[S2]));
    assert!(beta.missing);

    let gamma = &record.store("gamma").unwrap().sources[0];
    assert_eq!(gamma.runtime_id, claude_own);
    assert_eq!(gamma.filters.include, Some(filter(&[], &[S3])));
    assert_eq!(gamma.filters.exclude, filter(&[HOMES], &[]));

    let codex = &record.store("delta-g2").unwrap().sources[0];
    assert_eq!(codex.kind(), "codex");
    assert_eq!(codex.runtime_id, ids::runtime_id("codex", "~/.codex"));
    assert_eq!(codex.walk_root, Path::new(HOME_U).join(".codex"));
    assert_eq!(codex.filters.include, None);
    assert_eq!(codex.filters.exclude, filter(&[HOMES], &[S4]));

    assert!(record.store("empty").unwrap().sources.is_empty());
}

/// The example's "Read" paragraph, line by line, through the selections
/// each store's engine is given.
#[test]
fn the_example_reads_as_its_paragraph_says() {
    let record = parse_at(&valid(), Path::new(HOME_U)).unwrap();
    let own = ids::runtime_id("claude-code", "~/.claude");
    let p1 = ids::runtime_id("claude-code", P1);
    let codex = ids::runtime_id("codex", "~/.codex");
    let homes = Some("/srv/work/homes/h1");
    let work = Some("/srv/work/app");
    let alpha = record.selections("alpha");
    let beta = record.selections("beta");
    let gamma = record.selections("gamma");
    let delta = record.selections("delta-g2");
    assert_eq!(
        [alpha.len(), beta.len(), gamma.len(), delta.len()],
        [2, 1, 1, 1]
    );
    assert!(record.selections("empty").is_empty());
    assert!(record.selections("delta").is_empty());

    // In the managed root, a session that worked under the homes is alpha's
    // (the clause applies: beta reads that root whole), any other is beta's,
    // and 2222… is nobody's.
    let a = alpha.get(&p1).unwrap();
    let b = beta.get(&p1).unwrap();
    assert!(a.root_read_whole && a.whole_pass() && a.take_in().is_none());
    assert!(a.shadowed_by.is_empty());
    assert_eq!(b.shadowed_by, std::slice::from_ref(&a.own));
    assert!(b.root_read_whole && b.whole_pass());
    assert!(a.selects(OTHER, homes) && !b.selects(OTHER, homes));
    assert!(!a.selects(OTHER, work) && b.selects(OTHER, work));
    assert!(!a.selects(S2, work) && !b.selects(S2, work));
    assert!(!a.selects(OTHER, None) && b.selects(OTHER, None));

    // In Claude Code's own root alpha takes 1111… by name; its take-in keeps
    // the project clause (skipping it, since nobody reads that root whole,
    // is the pipeline's). gamma takes 3333… and not 1111….
    let a = alpha.get(&own).unwrap();
    let g = gamma.get(&own).unwrap();
    assert!(!a.root_read_whole && !a.whole_pass());
    let take_in = a.take_in().unwrap();
    assert_eq!(take_in.sessions, BTreeSet::from([S1.to_owned()]));
    assert_eq!(take_in.projects.roots().collect::<Vec<_>>(), [HOMES]);
    assert!(a.selects(S1, work) && !a.selects(S3, work));
    assert_eq!(g.shadowed_by, std::slice::from_ref(&a.own));
    assert!(!g.root_read_whole);
    assert!(g.selects(S3, work) && !g.selects(S1, work));
    assert!(!g.selects(S3, homes), "gamma leaves the homes out");
    assert_eq!(
        g.take_in().unwrap().sessions,
        BTreeSet::from([S3.to_owned()])
    );

    // delta-g2 reads Codex's own root whole, less 4444… and the homes.
    let d = delta.get(&codex).unwrap();
    assert!(d.root_read_whole && d.whole_pass() && !d.is_plain());
    assert!(d.shadowed_by.is_empty());
    assert!(d.selects(OTHER, work) && d.selects(OTHER, None));
    assert!(!d.selects(S4, work) && !d.selects(OTHER, homes));

    // As a pass asks for them.
    let options = |selections: &Selections| IngestOptions {
        selections: Some(Arc::new(selections.clone())),
        ..IngestOptions::default()
    };
    assert!(matches!(
        options(&alpha).selection(&p1),
        SelectionFor::Whole(_)
    ));
    assert!(matches!(
        options(&alpha).selection(&own),
        SelectionFor::Selected(_)
    ));
    assert!(matches!(
        options(&gamma).selection(&own),
        SelectionFor::Selected(_)
    ));
    assert!(matches!(
        options(&delta).selection(&codex),
        SelectionFor::Whole(_)
    ));
    assert_eq!(options(&beta).selection(&own), SelectionFor::Nothing);
}

/// Where each refusal case is refused; `None` for a refusal of the whole
/// record.
fn place_of(case: &str) -> Option<String> {
    Some(match case {
        "format-unknown" | "format1-keys" => return None,
        "store-name-grammar" => "store \"Alpha\"".to_owned(),
        "store-name-reserved" => "store \"_x\"".to_owned(),
        "store-name-duplicate" | "store-in-delete" => "store \"alpha\"".to_owned(),
        "delete-name-grammar" => "delete #1 (\"Delta\")".to_owned(),
        "source-kind-unknown" => {
            format!(
                "store \"beta\" source #1 (kind \"nope\", root {:?})",
                fixture_root("/srv/agents/p1/x")
            )
        }
        "source-root-relative-1" => claude_place("alpha", 1, "~/x"),
        "source-root-relative-2" => claude_place("alpha", 1, "x/y"),
        "source-root-own" => claude_place("alpha", 1, "/home/u/.claude"),
        "source-root-shared" => claude_place("alpha", 2, "~/.claude"),
        "roots-nest" => claude_place("beta", 1, P1),
        "filter-session-id-1"
        | "filter-session-id-2"
        | "filter-session-id-3"
        | "filter-project-relative" => claude_place("alpha", 1, "~/.claude"),
        other => panic!("no place for case {other}"),
    })
}

#[test]
fn every_refusal_case_is_refused_with_its_reason_and_every_accepted_row_parses() {
    let rows: Vec<Value> = serde_json::from_str(REFUSALS).unwrap();
    let cases: Vec<&str> = rows
        .iter()
        .map(|row| row["case"].as_str().unwrap())
        .collect();
    assert_eq!(cases, CASES, "the fixture holds exactly the format's cases");
    let home = Path::new(HOME_U);
    for row in &rows {
        let case = row["case"].as_str().unwrap();
        let text = fixture_record(row["record"].clone());
        if row.get("accepted").is_some() {
            assert_eq!(row["accepted"], json!(true), "{case}");
            assert!(row.get("reason").is_none(), "{case}");
            let record = parse_at(&text, home).unwrap_or_else(|error| panic!("{case}: {error}"));
            let first = record.stores[0].sources.first();
            match case {
                "accepted-missing-root" => {
                    assert_eq!(
                        record.warnings,
                        [format!(
                            "warning: --enroll {P}: {}: root does not exist yet; its source reads missing",
                            claude_place("alpha", 1, "/srv/agents/missing/claude")
                        )]
                    );
                    assert!(first.unwrap().missing);
                }
                "accepted-unknown-fields" => {
                    assert_eq!(first.unwrap().filters.include, Some(filter(&[], &[S1])));
                }
                "accepted-include-null" => assert_eq!(first.unwrap().filters.include, None),
                "accepted-include-empty" => {
                    assert_eq!(first.unwrap().filters.include, Some(FilterSet::default()));
                }
                "accepted-store-no-source" => {
                    assert_eq!(record.stores[0].name, "empty");
                    assert!(first.is_none());
                }
                other => panic!("unexpected accepted case {other}"),
            }
            if case != "accepted-missing-root" {
                assert!(record.warnings.is_empty(), "{case}: {:?}", record.warnings);
            }
            continue;
        }
        let reason = row["reason"]
            .as_str()
            .unwrap_or_else(|| panic!("{case} has no reason"));
        let expected = match place_of(case) {
            Some(place) => format!("--enroll {P}: {place}: {reason}"),
            None => format!("--enroll {P}: {reason}"),
        };
        let error = parse_at(&text, home).expect_err(case);
        assert_eq!(error, expected, "{case}");
        // The dispatch reads every record the same way.
        let error = super::super::parse(&text, Path::new(P), &registry(), home).expect_err(case);
        assert_eq!(error, expected, "{case}");
    }

    // `source-root-own`'s root is the kind's own only with the home `/home/u`.
    let own = rows
        .iter()
        .find(|row| row["case"] == "source-root-own")
        .unwrap();
    let record = parse_at(
        &fixture_record(own["record"].clone()),
        Path::new(&fixture_root("/home/v")),
    )
    .unwrap();
    assert_eq!(record.warnings.len(), 1, "{:?}", record.warnings);
}

#[test]
fn include_absent_or_null_is_the_whole_root_and_present_is_exactly_its_lists() {
    let source = |include: Option<Value>| {
        let mut source = json!({ "kind": "claude-code", "label": "Kim" });
        if let Some(include) = include {
            source["include"] = include;
        }
        json!([source])
    };
    let record = parse(&record_of(json!([
        store("a", source(None)),
        store("b", source(Some(Value::Null))),
        store("c", source(Some(json!({})))),
        store("d", source(Some(json!({ "projects": [], "sessions": [] })))),
    ])))
    .unwrap();
    let filters = |name: &str| record.store(name).unwrap().sources[0].filters.clone();
    assert_eq!(filters("a").include, None);
    assert_eq!(filters("b").include, None);
    assert_eq!(filters("c").include, Some(FilterSet::default()));
    assert_eq!(filters("d").include, Some(FilterSet::default()));
    for name in ["a", "b", "c", "d"] {
        assert_eq!(filters(name).exclude, FilterSet::default());
        assert_eq!(
            record.store(name).unwrap().sources[0].label.as_deref(),
            Some("Kim")
        );
    }
    assert!(filters("a").is_whole() && filters("a").selects(OTHER, None));
    assert!(!filters("c").selects(OTHER, Some("/w")) && !filters("d").selects(S1, None));
}

#[test]
fn the_bounds_of_a_list_and_of_a_session_id() {
    let own = claude_place("alpha", 1, "~/.claude");
    let with = |include: Value| one_store(json!([{ "kind": "claude-code", "include": include }]));
    let sessions = |count: usize| (0..count).map(|at| format!("s{at}")).collect::<Vec<_>>();
    let projects = |count: usize| (0..count).map(|at| format!("/w/p{at}")).collect::<Vec<_>>();

    let record = parse(&with(json!({ "sessions": sessions(MAX_SESSIONS) }))).unwrap();
    let include = record.stores[0].sources[0].filters.include.clone().unwrap();
    assert_eq!(include.sessions.len(), 100_000);
    assert_eq!(
        refusal(&with(json!({ "sessions": sessions(MAX_SESSIONS + 1) }))),
        format!(
            "--enroll {P}: {own}: include.sessions: 100001 session ids in one list; at most 100000"
        )
    );
    let record = parse(&with(json!({ "projects": projects(MAX_PROJECTS) }))).unwrap();
    let include = record.stores[0].sources[0].filters.include.clone().unwrap();
    assert_eq!(include.projects.roots().count(), 4_096);
    assert_eq!(
        refusal(&with(json!({ "projects": projects(MAX_PROJECTS + 1) }))),
        format!("--enroll {P}: {own}: include.projects: 4097 projects in one list; at most 4096")
    );

    let session_refusal = |at: usize, clause: &str| {
        format!(
            "--enroll {P}: {own}: {clause}.sessions[{at}]: a session id is 1 to 256 bytes with no \"/\" and no NUL"
        )
    };
    parse(&with(json!({ "sessions": ["a".repeat(256)] }))).unwrap();
    // 128 two-byte characters are 256 bytes; 129 are not.
    parse(&with(json!({ "sessions": ["é".repeat(128)] }))).unwrap();
    for bad in [
        "a".repeat(257),
        "é".repeat(129),
        String::new(),
        "a/b".to_owned(),
        "a\0b".to_owned(),
    ] {
        assert_eq!(
            refusal(&with(json!({ "sessions": ["ok", bad] }))),
            session_refusal(1, "include")
        );
    }

    // A filter that leaves out is held to the same rules, under its own key.
    let excluding =
        |exclude: Value| one_store(json!([{ "kind": "claude-code", "exclude": exclude }]));
    assert_eq!(
        refusal(&excluding(json!({ "sessions": ["a/b"] }))),
        session_refusal(0, "exclude")
    );
    assert_eq!(
        refusal(&excluding(json!({ "projects": ["/w", "w"] }))),
        format!("--enroll {P}: {own}: exclude.projects[1]: a project is an absolute path")
    );
    assert_eq!(
        refusal(&excluding(
            json!({ "sessions": sessions(MAX_SESSIONS + 1) })
        )),
        format!(
            "--enroll {P}: {own}: exclude.sessions: 100001 session ids in one list; at most 100000"
        )
    );
    for relative in ["", "~/w", "w/x", "./w", "/w\0x"] {
        assert_eq!(
            refusal(&with(json!({ "projects": [relative] }))),
            format!("--enroll {P}: {own}: include.projects[0]: a project is an absolute path"),
            "{relative:?}"
        );
    }
    // Projects are normalised as `exclude_cwds` is.
    let record = parse(&with(json!({ "projects": ["/w/a/./", "/w/a", "/w//b"] }))).unwrap();
    let include = record.stores[0].sources[0].filters.include.clone().unwrap();
    assert_eq!(
        include.projects.roots().collect::<Vec<_>>(),
        ["/w/a", "/w/b"]
    );
}

#[test]
fn roots_are_compared_as_spelled_and_one_root_is_walked_by_one_source() {
    let at = |kind: &str, root: &str| json!({ "kind": kind, "root": root });
    let nested = |place: String, store: &str, number: usize| {
        format!(
            "--enroll {P}: {place}: is nested with store {store:?} source #{number}; one root is walked by one source"
        )
    };
    let codex_place = |store: &str, number: usize, root: &str| {
        let root = fixture_root(root);
        format!("store {store:?} source #{number} (kind \"codex\", root {root:?})")
    };

    // A root that holds a NUL names no directory: refused as a relative one.
    assert_eq!(
        refusal(&one_store(json!([at("claude-code", "/a\u{0}b")]))),
        format!(
            "--enroll {P}: {}: root must be an absolute path (`~` forms are refused)",
            claude_place("alpha", 1, "/a\u{0}b")
        )
    );

    // Two spellings of one root, in two stores and in one.
    assert_eq!(
        refusal(&record_of(json!([
            store("one", json!([at("claude-code", "/a/r")])),
            store("two", json!([at("claude-code", "/a/r/")])),
        ]))),
        nested(claude_place("two", 1, "/a/r/"), "one", 1)
    );
    assert_eq!(
        refusal(&one_store(json!([
            at("claude-code", "/a/r"),
            at("claude-code", "/a/./r")
        ]))),
        nested(claude_place("alpha", 2, "/a/./r"), "alpha", 1)
    );

    // A `..` is resolved against the component before it, as every root is
    // compared in its normal form: `/a/x/../r` is `/a/r` spelled again, and
    // `/a/r/../s` is a sibling of `/a/r`, kept and walked as spelled.
    assert_eq!(
        refusal(&record_of(json!([
            store("one", json!([at("claude-code", "/a/r")])),
            store("two", json!([at("claude-code", "/a/x/../r")])),
        ]))),
        nested(claude_place("two", 1, "/a/x/../r"), "one", 1)
    );
    let record = parse(&one_store(json!([
        at("claude-code", "/a/r"),
        at("claude-code", "/a/r/../s")
    ])))
    .unwrap();
    let sibling = &record.stores[0].sources[1];
    let spelled = fixture_root("/a/r/../s");
    assert_eq!(sibling.root.as_deref(), Some(spelled.as_str()));
    assert_eq!(sibling.walk_root, Path::new(&spelled));
    assert_eq!(sibling.runtime_id, ids::runtime_id("claude-code", &spelled));

    // Two kinds over one root, in one store and in two; and one inside the
    // other's.
    assert_eq!(
        refusal(&one_store(json!([
            at("claude-code", "/a/r"),
            at("codex", "/a/r")
        ]))),
        nested(codex_place("alpha", 2, "/a/r"), "alpha", 1)
    );
    assert_eq!(
        refusal(&record_of(json!([
            store("one", json!([at("claude-code", "/a/r")])),
            store("two", json!([at("codex", "/a/r")])),
        ]))),
        nested(codex_place("two", 1, "/a/r"), "one", 1)
    );
    assert_eq!(
        refusal(&record_of(json!([
            store("one", json!([at("codex", "/a/r/inner")])),
            store("two", json!([at("claude-code", "/a/r")])),
        ]))),
        nested(claude_place("two", 1, "/a/r"), "one", 1)
    );

    // A source with no root stands at its kind's own root.
    assert_eq!(
        refusal(&one_store(json!([
            { "kind": "claude-code" },
            at("codex", "/home/u/.claude/codex")
        ]))),
        nested(codex_place("alpha", 2, "/home/u/.claude/codex"), "alpha", 1)
    );

    // One (kind, root) twice in one store is shared; spelled the same in two
    // stores it is one runtime, which the later store reads less the earlier.
    assert_eq!(
        refusal(&one_store(json!([
            at("claude-code", "/a/r"),
            at("claude-code", "/a/r")
        ]))),
        format!(
            "--enroll {P}: {}: shares its kind and root with source #1",
            claude_place("alpha", 2, "/a/r")
        )
    );
    let record = parse(&record_of(json!([
        store("one", json!([at("claude-code", "/a/r")])),
        store(
            "two",
            json!([{ "kind": "claude-code", "root": "/a/r", "include": { "sessions": ["x"] } }])
        ),
    ])))
    .unwrap();
    let id = ids::runtime_id("claude-code", &fixture_root("/a/r"));
    assert_eq!(record.stores[0].sources[0].runtime_id, id);
    assert_eq!(record.stores[1].sources[0].runtime_id, id);
    let two = record.selections("two");
    let selection = two.get(&id).unwrap();
    assert_eq!(selection.shadowed_by.len(), 1);
    assert!(selection.root_read_whole);
    assert!(!selection.selects("x", None), "the earlier store reads it");

    // Siblings whose names share a prefix do not nest.
    parse(&one_store(json!([
        at("claude-code", "/a/r"),
        at("codex", "/a/rx")
    ])))
    .unwrap();

    // The kind's own root, a root inside it and a root holding it, the
    // first spelled once more through a `..`; beside a source with no root
    // too, where both would walk it.
    for root in [
        "/home/u/.claude",
        "/home/u/.claude/",
        "/home/u/work/../.claude",
        "/home/u/.claude/projects",
        "/home/u",
        "/",
    ] {
        let own = |number: usize| {
            format!(
                "--enroll {P}: {}: is the kind's own root or inside it; leave `root` out",
                claude_place("alpha", number, root)
            )
        };
        assert_eq!(
            refusal(&one_store(json!([at("claude-code", root)]))),
            own(1)
        );
        assert_eq!(
            refusal(&one_store(json!([
                { "kind": "claude-code" },
                at("claude-code", root)
            ]))),
            own(2)
        );
    }

    // A `..` out of the kind's own root names another folder: kept, beside
    // a source with no root, and walked as spelled.
    let record = parse(&one_store(json!([
        { "kind": "claude-code" },
        at("claude-code", "/home/u/.claude/../work")
    ])))
    .unwrap();
    let work = &record.stores[0].sources[1];
    assert_eq!(work.walk_root, Path::new(HOME_U).join(".claude/../work"));
    assert_ne!(work.runtime_id, record.stores[0].sources[0].runtime_id);

    // An unknown kind with no root has no `~` form to print.
    assert_eq!(
        refusal(&one_store(json!([{ "kind": "nope" }]))),
        format!(
            "--enroll {P}: store \"alpha\" source #1 (kind \"nope\", root \"\"): unknown agent kind"
        )
    );
}

#[test]
fn a_missing_root_or_a_file_is_a_warning_that_never_begins_like_a_refusal() {
    let temp = tempfile::tempdir().unwrap();
    let directory = temp.path().join("agents/kim");
    std::fs::create_dir_all(&directory).unwrap();
    let file = temp.path().join("agents/file");
    std::fs::write(&file, b"x").unwrap();
    let missing = temp.path().join("agents/never");
    let spelled = |root: &Path| root.to_string_lossy().into_owned();
    let at = |root: &Path| json!({ "kind": "claude-code", "root": spelled(root) });
    let record = parse(&one_store(json!([at(&directory), at(&file), at(&missing)]))).unwrap();
    let sources = &record.stores[0].sources;
    assert!(!sources[0].missing && sources[1].missing && sources[2].missing);
    assert_eq!(
        record.warnings,
        [
            format!(
                "warning: --enroll {P}: {}: root is not a directory; its source reads missing",
                claude_place("alpha", 2, &spelled(&file))
            ),
            format!(
                "warning: --enroll {P}: {}: root does not exist yet; its source reads missing",
                claude_place("alpha", 3, &spelled(&missing))
            ),
        ]
    );
    for warning in &record.warnings {
        assert!(warning.starts_with("warning: --enroll "), "{warning}");
        assert!(!warning.starts_with("--enroll"), "{warning}");
    }

    // The kind's own root is never warned about, whether it exists or not.
    let record = parse(&one_store(json!([{ "kind": "claude-code" }]))).unwrap();
    assert!(!Path::new(HOME_U).join(".claude").exists());
    assert!(record.warnings.is_empty());
    assert!(!record.stores[0].sources[0].missing);
}

#[test]
fn names_keys_and_delete_entries_refused_as_the_record_says() {
    // Format 1's keys are refused whatever they hold.
    for key in ["enabled_kinds", "runtimes", "exclude_cwds"] {
        for value in [Value::Null, json!([])] {
            let mut record = record_of(json!([]));
            record[key] = value;
            assert_eq!(
                refusal(&record),
                format!("--enroll {P}: enabled_kinds, runtimes and exclude_cwds are format 1's")
            );
        }
    }
    // `_` names are rosetta's, `_home` and `_legacy` included; in `delete`
    // every such name is outside the grammar.
    for name in ["_home", "_legacy", "_"] {
        assert_eq!(
            refusal(&record_of(json!([store(name, json!([]))]))),
            format!("--enroll {P}: store {name:?}: names beginning \"_\" are rosetta's own")
        );
        let mut record = record_of(json!([]));
        record["delete"] = json!(["kept", name]);
        assert_eq!(
            refusal(&record),
            format!(
                "--enroll {P}: delete #2 ({name:?}): a store name matches ^[a-z0-9][a-z0-9-]{{0,62}}$"
            )
        );
    }
    // A duplicate names the first store of its name.
    assert_eq!(
        refusal(&record_of(json!([
            store("a", json!([])),
            store("b", json!([])),
            store("b", json!([]))
        ]))),
        format!("--enroll {P}: store \"b\": duplicates store #2")
    );
    // A name to delete twice, or one no store has, is no refusal.
    let mut record = record_of(json!([store("kept", json!([]))]));
    record["delete"] = json!(["gone", "gone"]);
    assert_eq!(parse(&record).unwrap().delete, ["gone", "gone"]);
}

#[test]
fn a_format1_enrollment_is_one_home_store_with_the_ids_its_targets_have() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let kim = temp.path().join("agents/kim");
    let lee = temp.path().join("agents/lee");
    std::fs::create_dir_all(&kim).unwrap();
    std::fs::create_dir_all(&lee).unwrap();
    let text = json!({
        "format": 1,
        "enabled_kinds": ["codex", "claude-code", "not-an-agent"],
        "runtimes": [
            { "kind": "claude-code", "data_root": kim.to_string_lossy(), "label": "Kim" },
            { "kind": "codex", "data_root": lee.to_string_lossy() },
        ],
        "exclude_cwds": ["/w/client"],
    })
    .to_string();
    let path = temp.path().join("enrollment.json");
    std::fs::write(&path, &text).unwrap();
    let enrollment = Enrollment::parse(&text, &path, &registry(), &home).unwrap();
    let record = Record::from_format1(enrollment.clone(), &registry(), &home);
    assert_eq!(record.format, 1);
    assert_eq!(record.path, path);
    assert!(record.delete.is_empty() && record.warnings.is_empty());
    assert!(record.format1.is_some());
    assert_eq!(record.stores.len(), 1);
    let sources = &record.store(super::super::paths::HOME).unwrap().sources;

    // One for one, the ids and roots `resolve_targets` gives for the same
    // file and home: the discovered targets of the enabled kinds, then the
    // enrolled ones.
    let targets = resolve_targets(
        &registry(),
        &home,
        Some(&enrollment),
        &IngestOptions::default(),
        &Instrument::new(),
    )
    .unwrap();
    let expected: Vec<(&str, &Path, &str)> = targets
        .iter()
        .filter(|target| {
            target.is_enrolled()
                || enrollment
                    .enabled_kinds
                    .iter()
                    .any(|kind| kind == target.kind())
        })
        .map(|target| (target.id(), target.root.as_path(), target.kind()))
        .collect();
    let built: Vec<(&str, &Path, &str)> = sources
        .iter()
        .map(|source| {
            (
                source.runtime_id.as_str(),
                source.walk_root.as_path(),
                source.kind(),
            )
        })
        .collect();
    assert_eq!(built, expected);
    assert_eq!(built.len(), 4);
    assert_eq!(
        [sources[0].kind(), sources[1].kind()],
        ["claude-code", "codex"]
    );
    assert_eq!(
        sources[0].runtime_id,
        ids::runtime_id("claude-code", "~/.claude")
    );
    assert_eq!(sources[0].root, None);
    assert_eq!(sources[2].root.as_deref(), Some(&*kim.to_string_lossy()));
    assert_eq!(sources[2].label.as_deref(), Some("Kim"));
    assert_eq!(sources[3].label, None);
    for source in sources {
        assert_eq!(source.filters.include, None);
        assert_eq!(source.filters.exclude.projects, enrollment.exclude_cwds);
        assert!(source.filters.exclude.sessions.is_empty());
        assert!(!source.missing);
    }

    let loaded = super::super::load(&path, &registry(), &home).unwrap();
    assert_eq!(loaded.format, 1);
    assert!(loaded.format1.is_some());
    let ids: Vec<&str> = loaded.stores[0]
        .sources
        .iter()
        .map(|source| source.runtime_id.as_str())
        .collect();
    assert_eq!(ids, built.iter().map(|(id, _, _)| *id).collect::<Vec<_>>());
}

#[test]
fn enrollment_format_decides_the_parser_and_other_commands_refuse_format_2() {
    let home = Path::new(HOME_U);
    let path = Path::new(P);
    let dispatch = |text: &str| super::super::parse(text, path, &registry(), home);

    // Every command but `serve` parses through `Enrollment`, which keeps
    // "unsupported enrollment format <n>" for both.
    assert_eq!(
        Enrollment::parse(VALID, path, &registry(), home).unwrap_err(),
        format!(
            "--enroll {P}: unsupported enrollment format 2 for this command (only `serve` reads format 2)"
        )
    );
    let format3 = format!(
        "--enroll {P}: unsupported enrollment format 3 (this daemon reads formats 1 and 2)"
    );
    assert_eq!(
        Enrollment::parse(r#"{"format":3}"#, path, &registry(), home).unwrap_err(),
        format3
    );
    assert_eq!(
        dispatch(r#"{"format":3,"stores":[]}"#).unwrap_err(),
        format3
    );

    // The dispatch reads both formats.
    assert_eq!(dispatch(&valid()).unwrap().format, 2);
    let one = dispatch(r#"{"format":1,"exclude_cwds":["/w"]}"#).unwrap();
    assert_eq!(one.format, 1);
    assert_eq!(one.stores[0].name, "_home");
    assert!(one.stores[0].sources.is_empty());
    // A format-1 text given to the format-2 parser is read as the dispatch
    // reads it, never refused in words that contradict themselves.
    let direct = Record::parse(r#"{"format":1}"#, path, &registry(), home).unwrap();
    assert_eq!(direct.format, 1);
    assert_eq!(direct.stores[0].name, "_home");

    // No format, or no JSON: the words of an unreadable file, whoever reads it.
    for text in [
        "{",
        r#"{"stores":[]}"#,
        r#"{"format":"2","stores":[]}"#,
        "[]",
    ] {
        for error in [
            dispatch(text).unwrap_err(),
            Enrollment::parse(text, path, &registry(), home).unwrap_err(),
            Record::parse(text, path, &registry(), home).unwrap_err(),
        ] {
            assert!(
                error.starts_with(&format!("--enroll {P}: not a valid enrollment file: ")),
                "{text}: {error}"
            );
        }
    }

    // `load` reads a file of either format, and names one it cannot read.
    let temp = tempfile::tempdir().unwrap();
    let two = temp.path().join("two.json");
    std::fs::write(&two, valid()).unwrap();
    let record = super::super::load(&two, &registry(), home).unwrap();
    assert_eq!((record.format, record.stores.len()), (2, 5));
    assert_eq!(record.path, two);
    let error =
        super::super::load(&temp.path().join("absent.json"), &registry(), home).unwrap_err();
    assert!(error.starts_with("reading --enroll "), "{error}");
}

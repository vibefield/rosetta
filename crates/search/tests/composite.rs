use std::sync::Arc;

use rosetta_search::{
    CompositeSearch, KeepHit, SearchBackend, SearchBuildProgress, SearchBuildStage, SearchError,
    SearchHit, SearchOutput, SearchQuery, SearchReadiness, SearchState, TextQuery,
};

/// A backend that answers a fixed state and a fixed list of hits.
struct Fake {
    state: SearchState,
    hits: Vec<SearchHit>,
    error: Option<SearchError>,
}

impl SearchBackend for Fake {
    fn state(&self) -> SearchState {
        self.state.clone()
    }

    fn search(&self, query: SearchQuery) -> Result<SearchOutput, SearchError> {
        if let Some(error) = &self.error {
            return Err(error.clone());
        }
        Ok(SearchOutput {
            state: self.state.clone(),
            hits: self
                .hits
                .iter()
                .take(query.limit as usize)
                .cloned()
                .collect(),
        })
    }
}

const ALL: [SearchReadiness; 5] = [
    SearchReadiness::Failed,
    SearchReadiness::Building,
    SearchReadiness::CatchingUp,
    SearchReadiness::Stale,
    SearchReadiness::Ready,
];

fn state(readiness: SearchReadiness, epoch: Option<&str>) -> SearchState {
    SearchState {
        readiness,
        progress: None,
        projection_epoch: epoch.map(str::to_owned),
        revision: Some(7),
    }
}

fn hit(timeline_id: &str, score: f64) -> SearchHit {
    SearchHit {
        timeline_id: timeline_id.into(),
        session_id: format!("s-{timeline_id}"),
        kind: "user".into(),
        at: Some(1),
        snippet: format!("snippet {timeline_id}"),
        score,
    }
}

fn fake(state: SearchState, hits: Vec<SearchHit>) -> Arc<dyn SearchBackend> {
    Arc::new(Fake {
        state,
        hits,
        error: None,
    })
}

fn failing(error: SearchError) -> Arc<dyn SearchBackend> {
    Arc::new(Fake {
        state: state(SearchReadiness::Ready, None),
        hits: Vec::new(),
        error: Some(error),
    })
}

fn keep_all() -> Arc<KeepHit> {
    Arc::new(|_: &str, _: &SearchHit| true)
}

fn query(limit: i64) -> SearchQuery {
    SearchQuery {
        text: TextQuery::parse("needle").unwrap(),
        prefix: false,
        limit,
        session: None,
        sessions: Vec::new(),
        runtime: None,
        agent: None,
        project: None,
        kind: None,
        is_error: None,
        after_ts: None,
        before_ts: None,
    }
}

fn named(entries: Vec<(&str, Arc<dyn SearchBackend>)>) -> Vec<(String, Arc<dyn SearchBackend>)> {
    entries
        .into_iter()
        .map(|(name, backend)| (name.to_owned(), backend))
        .collect()
}

fn ids(output: &SearchOutput) -> Vec<&str> {
    output.hits.iter().map(|h| h.timeline_id.as_str()).collect()
}

#[test]
fn one_backend_passes_state_and_hits_through_unchanged() {
    let own = state(SearchReadiness::Stale, Some("epoch-a"));
    let hits = vec![hit("t2", 3.5), hit("t1", -1.0)];
    let backend = fake(own.clone(), hits.clone());
    let direct = backend.search(query(10)).unwrap();
    let composite = CompositeSearch::new(named(vec![("home", backend)]), keep_all());
    let output = composite.search(query(10)).unwrap();
    assert_eq!(output, direct);
    assert_eq!(output.state, own);
    assert_eq!(output.hits, hits);
    assert_eq!(composite.state(), own);
}

#[test]
fn one_backend_applies_keep_to_its_hits() {
    let backend = fake(
        state(SearchReadiness::Ready, None),
        vec![hit("t1", 1.0), hit("t2", 2.0)],
    );
    let keep: Arc<KeepHit> = Arc::new(|_: &str, h: &SearchHit| h.timeline_id != "t1");
    let composite = CompositeSearch::new(named(vec![("home", backend)]), keep);
    assert_eq!(ids(&composite.search(query(10)).unwrap()), vec!["t2"]);
}

#[test]
fn no_backend_is_ready_and_empty() {
    let composite = CompositeSearch::new(Vec::new(), keep_all());
    let expected = SearchState {
        readiness: SearchReadiness::Ready,
        progress: None,
        projection_epoch: None,
        revision: None,
    };
    assert_eq!(composite.state(), expected);
    let output = composite.search(query(5)).unwrap();
    assert_eq!(output.state, expected);
    assert!(output.hits.is_empty());
}

/// The fold of two stores' readiness, for every pair, read in both orders. A
/// set that is partly readable is searched and says `catching-up`; `failed`
/// only when every store failed; when no store serves hits, the least ready of
/// those that have not failed.
#[test]
fn readiness_of_every_pair_follows_the_fold() {
    use SearchReadiness::{Building as B, CatchingUp as C, Failed as F, Ready as R, Stale as S};
    let table = [
        (F, F, F),
        (F, B, B),
        (F, C, C),
        (F, S, S),
        (F, R, C),
        (B, B, B),
        (B, C, C),
        (B, S, B),
        (B, R, C),
        (C, C, C),
        (C, S, C),
        (C, R, C),
        (S, S, S),
        (S, R, C),
        (R, R, R),
    ];
    for (i, a) in ALL.iter().enumerate() {
        for b in &ALL[i..] {
            assert!(
                table
                    .iter()
                    .any(|(x, y, _)| (x, y) == (a, b) || (x, y) == (b, a)),
                "the table names {a:?} with {b:?}"
            );
        }
    }
    for (a, b, expected) in table {
        for (first, second) in [(a, b), (b, a)] {
            let composite = CompositeSearch::new(
                named(vec![
                    ("a", fake(state(first, None), Vec::new())),
                    ("b", fake(state(second, None), Vec::new())),
                ]),
                keep_all(),
            );
            assert_eq!(
                composite.state().readiness,
                expected,
                "{first:?} with {second:?}"
            );
            assert_eq!(
                composite.search(query(3)).unwrap().state.readiness,
                expected,
                "{first:?} with {second:?} in a search"
            );
        }
    }
}

#[test]
fn three_backends_pick_the_least_ready() {
    let composite = CompositeSearch::new(
        named(vec![
            ("a", fake(state(SearchReadiness::Ready, None), Vec::new())),
            (
                "b",
                fake(state(SearchReadiness::CatchingUp, None), Vec::new()),
            ),
            ("c", fake(state(SearchReadiness::Stale, None), Vec::new())),
        ]),
        keep_all(),
    );
    assert_eq!(composite.state().readiness, SearchReadiness::CatchingUp);
}

#[test]
fn progress_is_the_first_least_ready_backends() {
    let progress = |done: u64| SearchBuildProgress {
        stage: SearchBuildStage::Indexing,
        documents_done: done,
        documents_total: 100,
    };
    let building = |done: u64| SearchState {
        progress: Some(progress(done)),
        ..state(SearchReadiness::Building, None)
    };
    let composite = CompositeSearch::new(
        named(vec![
            ("a", fake(state(SearchReadiness::Ready, None), Vec::new())),
            ("b", fake(building(10), Vec::new())),
            ("c", fake(building(90), Vec::new())),
        ]),
        keep_all(),
    );
    assert_eq!(composite.state().progress, Some(progress(10)));
    assert_eq!(
        composite.search(query(3)).unwrap().state.progress,
        Some(progress(10))
    );
}

#[test]
fn a_failed_store_gives_neither_the_readiness_nor_the_progress_while_another_has_not_failed() {
    let progress = SearchBuildProgress {
        stage: SearchBuildStage::Indexing,
        documents_done: 40,
        documents_total: 100,
    };
    let building = SearchState {
        progress: Some(progress.clone()),
        ..state(SearchReadiness::Building, None)
    };
    let composite = CompositeSearch::new(
        named(vec![
            ("a", fake(state(SearchReadiness::Failed, None), Vec::new())),
            (
                "b",
                fake(state(SearchReadiness::Ready, None), vec![hit("b1", 1.0)]),
            ),
            ("c", fake(building, Vec::new())),
        ]),
        keep_all(),
    );
    let output = composite.search(query(5)).unwrap();
    assert_eq!(output.state.readiness, SearchReadiness::CatchingUp);
    assert_eq!(output.state.progress, Some(progress));
    assert_eq!(ids(&output), vec!["b1"]);
    assert_eq!(composite.state(), output.state);
}

#[test]
fn every_store_failed_is_failed() {
    let composite = CompositeSearch::new(
        named(vec![
            ("a", fake(state(SearchReadiness::Failed, None), Vec::new())),
            ("b", fake(state(SearchReadiness::Failed, None), Vec::new())),
            ("c", fake(state(SearchReadiness::Failed, None), Vec::new())),
        ]),
        keep_all(),
    );
    assert_eq!(composite.state().readiness, SearchReadiness::Failed);
    let output = composite.search(query(5)).unwrap();
    assert_eq!(output.state.readiness, SearchReadiness::Failed);
    assert!(output.hits.is_empty());
}

#[test]
fn epoch_is_sixteen_hex_independent_of_backend_order_and_revision_is_none() {
    let a = || fake(state(SearchReadiness::Ready, Some("ea")), Vec::new());
    let b = || fake(state(SearchReadiness::Ready, Some("eb")), Vec::new());
    let forward = CompositeSearch::new(named(vec![("a", a()), ("b", b())]), keep_all());
    let reverse = CompositeSearch::new(named(vec![("b", b()), ("a", a())]), keep_all());
    let epoch = forward.state().projection_epoch.unwrap();
    assert_eq!(epoch.len(), 16);
    assert!(
        epoch
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    );
    assert_eq!(
        reverse.state().projection_epoch.as_deref(),
        Some(epoch.as_str())
    );
    assert_eq!(forward.state().revision, None);
    let output = forward.search(query(3)).unwrap();
    assert_eq!(
        output.state.projection_epoch.as_deref(),
        Some(epoch.as_str())
    );
    assert_eq!(output.state.revision, None);
    let expected = blake3::hash(b"a:ea\nb:eb").to_hex()[..16].to_owned();
    assert_eq!(epoch, expected);
}

#[test]
fn epoch_changes_when_a_stores_epoch_changes() {
    let make = |epoch: &str| {
        CompositeSearch::new(
            named(vec![
                (
                    "a",
                    fake(state(SearchReadiness::Ready, Some("ea")), Vec::new()),
                ),
                (
                    "b",
                    fake(state(SearchReadiness::Ready, Some(epoch)), Vec::new()),
                ),
            ]),
            keep_all(),
        )
        .state()
        .projection_epoch
    };
    assert_ne!(make("eb"), make("ec"));
}

#[test]
fn a_store_with_no_epoch_still_yields_a_value() {
    let composite = CompositeSearch::new(
        named(vec![
            ("a", fake(state(SearchReadiness::Ready, None), Vec::new())),
            ("b", fake(state(SearchReadiness::Ready, None), Vec::new())),
        ]),
        keep_all(),
    );
    let epoch = composite.state().projection_epoch.unwrap();
    assert_eq!(epoch, blake3::hash(b"a:\nb:").to_hex()[..16].to_owned());
    assert_eq!(composite.state().revision, None);
}

#[test]
fn hits_merge_by_score_ascending_then_timeline_id_and_cut_to_the_limit() {
    let composite = CompositeSearch::new(
        named(vec![
            (
                "a",
                fake(
                    state(SearchReadiness::Ready, None),
                    vec![hit("a1", -5.0), hit("a2", -2.0), hit("tie-b", -1.0)],
                ),
            ),
            (
                "b",
                fake(
                    state(SearchReadiness::Ready, None),
                    vec![hit("b1", -4.0), hit("tie-a", -1.0), hit("b3", 0.5)],
                ),
            ),
        ]),
        keep_all(),
    );
    let all = composite.search(query(10)).unwrap();
    assert_eq!(ids(&all), vec!["a1", "b1", "a2", "tie-a", "tie-b", "b3"]);
    let cut = composite.search(query(3)).unwrap();
    assert_eq!(ids(&cut), vec!["a1", "b1", "a2"]);
    // A hit is never rewritten.
    assert_eq!(cut.hits[0], hit("a1", -5.0));
}

#[test]
fn keep_refusing_a_hit_lets_the_next_best_take_its_place() {
    let build = |keep: Arc<KeepHit>| {
        CompositeSearch::new(
            named(vec![
                (
                    "a",
                    fake(
                        state(SearchReadiness::Ready, None),
                        vec![hit("a1", -5.0), hit("a2", -3.0)],
                    ),
                ),
                (
                    "b",
                    fake(
                        state(SearchReadiness::Ready, None),
                        vec![hit("b1", -4.0), hit("b2", -2.0)],
                    ),
                ),
            ]),
            keep,
        )
    };
    let all = build(keep_all()).search(query(2)).unwrap();
    assert_eq!(ids(&all), vec!["a1", "b1"]);
    let refuse_b1: Arc<KeepHit> =
        Arc::new(|store: &str, h: &SearchHit| !(store == "b" && h.timeline_id == "b1"));
    let kept = build(refuse_b1).search(query(2)).unwrap();
    assert_eq!(ids(&kept), vec!["a1", "a2"]);
}

#[test]
fn keep_is_told_the_store_that_answered() {
    let seen = Arc::new(std::sync::Mutex::new(Vec::<(String, String)>::new()));
    let sink = Arc::clone(&seen);
    let keep: Arc<KeepHit> = Arc::new(move |store: &str, h: &SearchHit| {
        sink.lock()
            .unwrap()
            .push((store.to_owned(), h.timeline_id.clone()));
        true
    });
    let composite = CompositeSearch::new(
        named(vec![
            (
                "a",
                fake(state(SearchReadiness::Ready, None), vec![hit("a1", 1.0)]),
            ),
            (
                "b",
                fake(state(SearchReadiness::Ready, None), vec![hit("b1", 2.0)]),
            ),
        ]),
        keep,
    );
    composite.search(query(5)).unwrap();
    let mut seen = seen.lock().unwrap().clone();
    seen.sort();
    assert_eq!(
        seen,
        vec![("a".into(), "a1".into()), ("b".into(), "b1".into())]
    );
}

#[test]
fn a_backends_error_is_the_composites_first_in_store_order() {
    let composite = CompositeSearch::new(
        named(vec![
            (
                "a",
                fake(state(SearchReadiness::Ready, None), vec![hit("a1", 1.0)]),
            ),
            ("b", failing(SearchError::Backend("b broke".into()))),
            ("c", failing(SearchError::InvalidQuery("c broke".into()))),
        ]),
        keep_all(),
    );
    assert_eq!(
        composite.search(query(5)).unwrap_err(),
        SearchError::Backend("b broke".into())
    );
}

/// A store that is building, stale or failed adds no hit, and the set it is
/// part of is still searched: the stores that serve hits answer, and the set
/// says `catching-up`, so a reader keeps full text on while one store builds.
#[test]
fn a_partly_readable_set_is_searched_and_says_catching_up() {
    for serving in [SearchReadiness::Ready, SearchReadiness::CatchingUp] {
        for readiness in [
            SearchReadiness::Failed,
            SearchReadiness::Building,
            SearchReadiness::Stale,
        ] {
            let composite = CompositeSearch::new(
                named(vec![
                    ("a", fake(state(serving, None), vec![hit("a1", 1.0)])),
                    ("b", fake(state(readiness, None), vec![hit("b1", -9.0)])),
                ]),
                keep_all(),
            );
            let output = composite.search(query(5)).unwrap();
            assert_eq!(
                output.state.readiness,
                SearchReadiness::CatchingUp,
                "{serving:?} with {readiness:?}"
            );
            assert_eq!(ids(&output), vec!["a1"], "{serving:?} with {readiness:?}");
            assert_eq!(
                composite.state().readiness,
                SearchReadiness::CatchingUp,
                "{serving:?} with {readiness:?}, the state alone"
            );
        }
    }
}

#[test]
fn no_store_that_serves_hits_is_the_least_ready_of_those_not_failed() {
    let composite = CompositeSearch::new(
        named(vec![
            (
                "a",
                fake(state(SearchReadiness::Stale, None), vec![hit("a1", 1.0)]),
            ),
            ("b", fake(state(SearchReadiness::Failed, None), Vec::new())),
            (
                "c",
                fake(state(SearchReadiness::Building, None), vec![hit("c1", 2.0)]),
            ),
        ]),
        keep_all(),
    );
    let output = composite.search(query(5)).unwrap();
    assert_eq!(output.state.readiness, SearchReadiness::Building);
    assert!(output.hits.is_empty());
}

#[test]
fn a_catching_up_backend_keeps_its_hits_and_makes_the_composite_catching_up() {
    let composite = CompositeSearch::new(
        named(vec![
            (
                "a",
                fake(state(SearchReadiness::Ready, None), vec![hit("a1", 1.0)]),
            ),
            (
                "b",
                fake(
                    state(SearchReadiness::CatchingUp, None),
                    vec![hit("b1", -9.0)],
                ),
            ),
        ]),
        keep_all(),
    );
    let output = composite.search(query(5)).unwrap();
    assert_eq!(output.state.readiness, SearchReadiness::CatchingUp);
    assert_eq!(ids(&output), vec!["b1", "a1"]);
}

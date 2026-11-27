//! Which sessions an enrollment source selects, and what a pass may open.
//!
//! A source is an agent kind and a root, with two filters: by project (a
//! working folder and everything under it) and by session (the agent's own
//! native id). Each filter can take in and leave out. This module is the
//! model of that choice and nothing else: it is pure (no IO, no clock), and no
//! adapter is consulted here.
//!
//! The enrollment record's rules this model carries, numbered as the record's
//! format numbers them:
//!
//! - **Rule 1, order is precedence.** A session belongs to the first store, in
//!   record order, with a source over its runtime that selects it. Each source
//!   selects its own choice less what earlier stores' sources over the same
//!   (kind, root) select ([`EffectiveSelection::shadowed_by`]).
//! - **Rule 3, selection**, judged on the session's ROOT session (a child goes
//!   where its root goes): `(include absent OR id in include.sessions OR cwd
//!   under include.projects) AND id not in exclude.sessions AND NOT (cwd under
//!   exclude.projects)`. "Under" is [`CwdExclusions`]' own rule: lexical, on
//!   component boundaries. A root session with no recorded working folder
//!   matches no project clause, in `include` or in `exclude`.
//! - **Rule 4.** `include` absent (or `null`) reads the whole root. `include`
//!   present reads exactly its lists, so an empty one selects and opens
//!   nothing.
//! - **Rule 7.** A take-in by project is applied to what a pass opens only
//!   where the agent can name a folder's sessions, or where the same (kind,
//!   root) is read whole anyway; elsewhere the meta phase drops that clause
//!   from what it opens. It limits what a source OPENS, never what its store
//!   KEEPS.
//!
//! So there are two questions, kept apart:
//!
//! - [`SourceFilters::selects`] and [`EffectiveSelection::selects`] judge
//!   BELONGING: rule 3 in full, on the working folder a store recorded, for
//!   every agent alike. Keeping a session, owning it and moving it between
//!   stores are judged by it.
//! - [`EffectiveSelection::take_in`] is what a pass may OPEN. It is a list,
//!   not a verdict: where rule 7 drops the project clause the meta phase opens
//!   by session alone, while `selects` still keeps a held session whose
//!   recorded folder is under a taken-in project.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use crate::exclusions::CwdExclusions;

/// One filter of a source: working folders (each with everything under it)
/// and native session ids. Both empty is a filter that names nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FilterSet {
    pub projects: CwdExclusions,
    pub sessions: BTreeSet<String>,
}

impl FilterSet {
    /// Whether this filter names no project and no session.
    pub fn is_empty(&self) -> bool {
        self.projects.is_empty() && self.sessions.is_empty()
    }

    /// Whether `id` is named, or `cwd` lies under a named project. A session
    /// with no recorded working folder matches no project.
    fn names(&self, root_native_id: &str, root_cwd: Option<&str>) -> bool {
        self.sessions.contains(root_native_id)
            || root_cwd.is_some_and(|cwd| self.projects.excludes(cwd))
    }
}

/// A source's two filters. `include: None` takes in the whole root (rule 4);
/// `Some` takes in exactly its lists. `exclude` leaves out, and always wins.
/// The default is the whole root with nothing left out.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourceFilters {
    pub include: Option<FilterSet>,
    pub exclude: FilterSet,
}

impl SourceFilters {
    /// Rule 3 in full: whether this source selects the session whose ROOT
    /// session has native id `root_native_id` and recorded working folder
    /// `root_cwd`. This is belonging, not what a pass may open (see
    /// [`EffectiveSelection::take_in`]).
    pub fn selects(&self, root_native_id: &str, root_cwd: Option<&str>) -> bool {
        let taken_in = self
            .include
            .as_ref()
            .is_none_or(|include| include.names(root_native_id, root_cwd));
        taken_in && !self.exclude.names(root_native_id, root_cwd)
    }

    /// The whole root with nothing left out: `include` absent and `exclude`
    /// empty.
    pub fn is_whole(&self) -> bool {
        self.include.is_none() && self.exclude.is_empty()
    }
}

/// One source's selection as one pass over its runtime applies it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EffectiveSelection {
    /// The source's own filters.
    pub own: SourceFilters,
    /// Earlier stores' sources over the same (kind, root), in record order:
    /// what any of them selects, this source does not (rule 1).
    pub shadowed_by: Vec<SourceFilters>,
    /// Some source of the record over this (kind, root) has no `include`, so
    /// every session's metadata is read there anyway (rule 7).
    pub root_read_whole: bool,
}

impl EffectiveSelection {
    /// Whether the session is this source's: its own filters select it (rule
    /// 3) and no earlier store's source over the same root does (rule 1).
    /// Judged on the root session's native id and on the working folder
    /// recorded for it, for every agent alike: belonging, keeping, ownership
    /// and a move between stores are judged by this, never by what a pass
    /// could open.
    pub fn selects(&self, root_native_id: &str, root_cwd: Option<&str>) -> bool {
        self.own.selects(root_native_id, root_cwd)
            && !self
                .shadowed_by
                .iter()
                .any(|earlier| earlier.selects(root_native_id, root_cwd))
    }

    /// Whether a pass may read every session's metadata under the root and
    /// then keep what [`EffectiveSelection::selects`] keeps: the source takes
    /// in the whole root, or another source reads that root whole anyway.
    pub fn whole_pass(&self) -> bool {
        self.own.include.is_none() || self.root_read_whole
    }

    /// The source is the whole root, nothing is left out and nothing earlier
    /// shadows it: a pass runs exactly as it does with no selection at all.
    pub fn is_plain(&self) -> bool {
        self.own.is_whole() && self.shadowed_by.is_empty()
    }

    /// What a pass may OPEN. `None` for a whole pass
    /// ([`EffectiveSelection::whole_pass`]). Otherwise `include`'s lists,
    /// with the sessions this source leaves out by id removed; the projects
    /// stay as taken in, and the folders this source leaves out ride beside
    /// them, so that no folder under one is opened where its name says so.
    ///
    /// This is a list of what may be opened, not a verdict on belonging.
    /// Where the agent cannot name a folder's sessions without opening
    /// others, the meta phase drops the project clause from what it opens
    /// (rule 7); [`EffectiveSelection::selects`] never drops it. What a pass
    /// opens is still kept only where `selects` says so.
    pub fn take_in(&self) -> Option<TakeIn> {
        if self.whole_pass() {
            return None;
        }
        let include = self.own.include.as_ref()?;
        Some(TakeIn {
            sessions: include
                .sessions
                .difference(&self.own.exclude.sessions)
                .cloned()
                .collect(),
            projects: include.projects.clone(),
            excluded_projects: self.own.exclude.projects.clone(),
        })
    }
}

/// What a pass that opens only chosen sessions may open: these native ids,
/// and the sessions under these working folders where the agent can name
/// them. Both empty opens nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TakeIn {
    pub sessions: BTreeSet<String>,
    pub projects: CwdExclusions,
    /// The source's own left-out folders. A session whose folder is known
    /// before it is opened, and lies under one of these, is never opened.
    pub excluded_projects: CwdExclusions,
}

/// One engine's selections, by runtime id. A runtime absent from the map
/// reads NOTHING: a selection fails closed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Selections(BTreeMap<String, Arc<EffectiveSelection>>);

impl Selections {
    pub fn new(by_runtime: BTreeMap<String, Arc<EffectiveSelection>>) -> Self {
        Self(by_runtime)
    }

    /// The selection of `runtime_id`. `None`: that runtime reads nothing.
    pub fn get(&self, runtime_id: &str) -> Option<&Arc<EffectiveSelection>> {
        self.0.get(runtime_id)
    }

    /// Set the selection of `runtime_id`, answering the one it replaced.
    pub fn insert(
        &mut self,
        runtime_id: impl Into<String>,
        selection: Arc<EffectiveSelection>,
    ) -> Option<Arc<EffectiveSelection>> {
        self.0.insert(runtime_id.into(), selection)
    }

    /// Every runtime's selection, in runtime-id order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &Arc<EffectiveSelection>)> {
        self.0
            .iter()
            .map(|(runtime_id, selection)| (runtime_id.as_str(), selection))
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl FromIterator<(String, Arc<EffectiveSelection>)> for Selections {
    fn from_iter<I: IntoIterator<Item = (String, Arc<EffectiveSelection>)>>(iter: I) -> Self {
        Self(iter.into_iter().collect())
    }
}

/// How a pass reads one runtime ([`crate::IngestOptions::selection`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelectionFor {
    /// No selection applies: the pass runs exactly as it always has.
    Plain,
    /// Read every session's metadata, then keep what the selection selects.
    Whole(Arc<EffectiveSelection>),
    /// Open only what [`EffectiveSelection::take_in`] names, then keep what
    /// the selection selects.
    Selected(Arc<EffectiveSelection>),
    /// The runtime has no selection: open nothing.
    Nothing,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::IngestOptions;

    fn ids(sessions: &[&str]) -> BTreeSet<String> {
        sessions.iter().map(|id| (*id).to_owned()).collect()
    }

    fn folders(projects: &[&str]) -> CwdExclusions {
        CwdExclusions::new(projects.iter().map(|project| (*project).to_owned())).unwrap()
    }

    fn set(projects: &[&str], sessions: &[&str]) -> FilterSet {
        FilterSet {
            projects: folders(projects),
            sessions: ids(sessions),
        }
    }

    fn source(include: Option<FilterSet>, exclude: FilterSet) -> SourceFilters {
        SourceFilters { include, exclude }
    }

    fn alone(own: SourceFilters) -> EffectiveSelection {
        EffectiveSelection {
            own,
            shadowed_by: Vec::new(),
            root_read_whole: false,
        }
    }

    /// The sessions every table row is judged against: a root session's native
    /// id and the working folder recorded for it.
    const SESSIONS: &[(&str, Option<&str>)] = &[
        ("a", Some("/w/app")),
        ("b", Some("/w/app/sub")),
        ("c", Some("/w/app-b")),
        ("d", Some("/w/other")),
        ("e", None),
    ];

    /// Which of [`SESSIONS`] `filters` selects, by id.
    fn selected(filters: &SourceFilters) -> Vec<&'static str> {
        SESSIONS
            .iter()
            .filter(|(id, cwd)| filters.selects(id, *cwd))
            .map(|(id, _)| *id)
            .collect()
    }

    /// One row of the selection table.
    fn case(
        name: &'static str,
        filters: SourceFilters,
        expected: &'static [&'static str],
    ) -> (&'static str, SourceFilters, &'static [&'static str]) {
        (name, filters, expected)
    }

    #[test]
    fn rule3_rule4_the_selection_table() {
        let nothing = FilterSet::default;
        let cases = [
            // Rule 4: absent (and `null`, which reads as absent) is the whole root.
            case(
                "rule4 include absent or null",
                source(None, nothing()),
                &["a", "b", "c", "d", "e"],
            ),
            // Rule 4: present reads exactly its lists, so `{}` reads nothing.
            case(
                "rule4 include {}",
                source(Some(FilterSet::default()), nothing()),
                &[],
            ),
            case(
                "rule4 include with both lists empty",
                source(Some(set(&[], &[])), nothing()),
                &[],
            ),
            case(
                "rule3 include sessions only",
                source(Some(set(&[], &["a", "e", "zz"])), nothing()),
                &["a", "e"],
            ),
            // Component boundaries: `/w/app` does not take in `/w/app-b`.
            case(
                "rule3 include projects only",
                source(Some(set(&["/w/app"], &[])), nothing()),
                &["a", "b"],
            ),
            case(
                "rule3 include both add up",
                source(Some(set(&["/w/app/sub"], &["d"])), nothing()),
                &["b", "d"],
            ),
            case(
                "rule3 exclude sessions alone",
                source(None, set(&[], &["a", "e"])),
                &["b", "c", "d"],
            ),
            // A session with no working folder is not left out by a project.
            case(
                "rule3 exclude projects alone",
                source(None, set(&["/w/app"], &[])),
                &["c", "d", "e"],
            ),
            case(
                "rule3 exclude both alone",
                source(None, set(&["/w/app-b"], &["d"])),
                &["a", "b", "e"],
            ),
            case(
                "rule3 include sessions, exclude the same session",
                source(Some(set(&[], &["a", "b"])), set(&[], &["a"])),
                &["b"],
            ),
            case(
                "rule3 include sessions, exclude their project",
                source(Some(set(&[], &["a", "d", "e"])), set(&["/w/app"], &[])),
                &["d", "e"],
            ),
            case(
                "rule3 include projects, exclude a session under them",
                source(Some(set(&["/w/app"], &[])), set(&[], &["b"])),
                &["a"],
            ),
            case(
                "rule3 include projects, exclude a folder under them",
                source(
                    Some(set(&["/w"], &[])),
                    set(&["/w/app/sub", "/w/other"], &[]),
                ),
                &["a", "c"],
            ),
            case(
                "rule3 include both, exclude both",
                source(
                    Some(set(&["/w/app"], &["c", "d"])),
                    set(&["/w/other"], &["a"]),
                ),
                &["b", "c"],
            ),
            case(
                "rule3 an empty include stays empty whatever is excluded",
                source(Some(FilterSet::default()), set(&["/w"], &["a"])),
                &[],
            ),
        ];
        for (name, filters, expected) in cases {
            assert_eq!(selected(&filters), expected, "{name}");
            // A source alone selects exactly what its filters select.
            let selection = alone(filters.clone());
            let alone_selected: Vec<_> = SESSIONS
                .iter()
                .filter(|(id, cwd)| selection.selects(id, *cwd))
                .map(|(id, _)| *id)
                .collect();
            assert_eq!(alone_selected, expected, "{name} (alone)");
        }
    }

    #[test]
    fn rule3_a_root_with_no_working_folder_matches_no_project_clause() {
        let everything = folders(&["/"]);
        let include = source(
            Some(FilterSet {
                projects: everything.clone(),
                sessions: BTreeSet::new(),
            }),
            FilterSet::default(),
        );
        assert!(include.selects("a", Some("/w/app")));
        assert!(!include.selects("a", None), "in include");
        let exclude = source(
            None,
            FilterSet {
                projects: everything,
                sessions: BTreeSet::new(),
            },
        );
        assert!(!exclude.selects("a", Some("/w/app")));
        assert!(exclude.selects("a", None), "in exclude");
        // A recorded folder that is not absolute is under no project either.
        assert!(!include.selects("a", Some("w/app")));
        assert!(!include.selects("a", Some("")));
        assert!(exclude.selects("a", Some("")));
    }

    #[test]
    fn rule3_under_is_the_exclusions_rule() {
        let filters = source(Some(set(&["/w/old/../app//./"], &[])), FilterSet::default());
        for cwd in ["/w/app", "/w/app/", "/w//app/./x", "/w/app/x/../y"] {
            assert!(filters.selects("s", Some(cwd)), "{cwd}");
        }
        for cwd in ["/w", "/w/app-b", "/w/App", "/w/app/../other", "w/app"] {
            assert!(!filters.selects("s", Some(cwd)), "{cwd}");
        }
    }

    #[test]
    fn rule1_shadows_subtract() {
        // An earlier store takes in session "d" and every session under /w/app.
        let earlier = source(Some(set(&["/w/app"], &["d"])), FilterSet::default());
        let whole = EffectiveSelection {
            own: SourceFilters::default(),
            shadowed_by: vec![earlier.clone()],
            root_read_whole: false,
        };
        let kept: Vec<_> = SESSIONS
            .iter()
            .filter(|(id, cwd)| whole.selects(id, *cwd))
            .map(|(id, _)| *id)
            .collect();
        assert_eq!(kept, ["c", "e"]);
        assert!(!whole.is_plain(), "a shadow is never plain");
        assert!(whole.own.is_whole());
        assert!(whole.whole_pass());
        assert_eq!(whole.take_in(), None);

        // Every shadow subtracts, not only the first.
        let twice = EffectiveSelection {
            shadowed_by: vec![
                earlier,
                source(Some(set(&[], &["e"])), FilterSet::default()),
            ],
            ..whole
        };
        assert!(!twice.selects("e", None));
        assert!(twice.selects("c", Some("/w/app-b")));

        // A shadow whose own leave-outs keep a session out leaves it here.
        let leaves_out = EffectiveSelection {
            own: SourceFilters::default(),
            shadowed_by: vec![source(None, set(&["/w/app"], &[]))],
            root_read_whole: false,
        };
        assert!(leaves_out.selects("a", Some("/w/app")));
        assert!(!leaves_out.selects("d", Some("/w/other")));
    }

    #[test]
    fn rule7_root_read_whole_makes_a_whole_pass() {
        let own = source(Some(set(&["/w/app"], &["d"])), set(&[], &["b"]));
        let selected = alone(own.clone());
        assert!(!selected.whole_pass());
        assert!(selected.take_in().is_some());

        let read_whole = EffectiveSelection {
            own,
            shadowed_by: Vec::new(),
            root_read_whole: true,
        };
        assert!(read_whole.whole_pass());
        assert_eq!(read_whole.take_in(), None);
        assert!(!read_whole.is_plain());
        // Rule 3 still decides what is kept.
        assert!(read_whole.selects("a", Some("/w/app")));
        assert!(read_whole.selects("d", Some("/w/other")));
        assert!(!read_whole.selects("b", Some("/w/app/sub")));
        assert!(!read_whole.selects("c", Some("/w/app-b")));
    }

    #[test]
    fn rule3_take_in_drops_excluded_ids_and_keeps_projects() {
        let selection = alone(source(
            Some(set(&["/w/app", "/w/other"], &["a", "b", "c"])),
            set(&["/w/app/sub"], &["b", "zz"]),
        ));
        let take_in = selection.take_in().expect("a selected pass");
        assert_eq!(take_in.sessions, ids(&["a", "c"]));
        assert_eq!(take_in.projects, folders(&["/w/app", "/w/other"]));
        assert_eq!(
            take_in.projects.roots().collect::<Vec<_>>(),
            ["/w/app", "/w/other"]
        );
        // The left-out folders ride beside what is taken in.
        assert_eq!(take_in.excluded_projects, folders(&["/w/app/sub"]));

        // Shadows do not narrow what may be opened; `selects` subtracts them.
        let shadowed = EffectiveSelection {
            shadowed_by: vec![source(Some(set(&[], &["a"])), FilterSet::default())],
            ..selection.clone()
        };
        assert_eq!(shadowed.take_in(), selection.take_in());
        assert!(!shadowed.selects("a", Some("/w/app")));

        // An empty include opens nothing.
        let empty = alone(source(Some(FilterSet::default()), set(&[], &["a"])));
        let take_in = empty.take_in().expect("a selected pass");
        assert!(take_in.sessions.is_empty());
        assert!(take_in.projects.is_empty());
        assert!(take_in.excluded_projects.is_empty());
    }

    #[test]
    fn rule7_selects_keeps_by_project_whatever_the_pass_may_open() {
        // A source that takes in by project, in a root nobody reads whole. No
        // adapter is asked anything here: whether the meta phase can open by
        // project for this agent is its own question (rule 7).
        let selection = alone(source(Some(set(&["/w/app"], &["d"])), FilterSet::default()));
        let take_in = selection.take_in().expect("a selected pass");
        // What may be opened: the session named, and the project's sessions
        // only where the agent can name them.
        assert_eq!(take_in.sessions, ids(&["d"]));
        assert_eq!(take_in.projects, folders(&["/w/app"]));
        // Opened by session alone, as where the project clause is dropped:
        let opened_by_session = |id: &str| take_in.sessions.contains(id);
        assert!(!opened_by_session("a"));
        // ...a session the store already holds, recorded under the project,
        // still belongs to it.
        assert!(selection.selects("a", Some("/w/app")));
        assert!(selection.selects("b", Some("/w/app/sub")));
        assert!(selection.selects("d", None));
        assert!(!selection.selects("c", Some("/w/app-b")));
    }

    #[test]
    fn is_plain_and_whole() {
        assert!(SourceFilters::default().is_whole());
        assert!(EffectiveSelection::default().is_plain());
        assert!(EffectiveSelection::default().whole_pass());
        // Any leave-out, or any include, is not plain.
        for own in [
            source(None, set(&[], &["a"])),
            source(None, set(&["/w"], &[])),
            source(Some(FilterSet::default()), FilterSet::default()),
            source(Some(set(&["/w"], &["a"])), FilterSet::default()),
        ] {
            assert!(!own.is_whole(), "{own:?}");
            assert!(!alone(own.clone()).is_plain(), "{own:?}");
        }
        // Whether another source reads the root whole does not change
        // plainness: a whole source with no shadow stays today's path.
        let read_whole = EffectiveSelection {
            own: SourceFilters::default(),
            shadowed_by: Vec::new(),
            root_read_whole: true,
        };
        assert!(read_whole.is_plain());
        assert!(FilterSet::default().is_empty());
        assert!(!set(&["/w"], &[]).is_empty());
        assert!(!set(&[], &["a"]).is_empty());
    }

    fn options(selections: Option<Selections>) -> IngestOptions {
        IngestOptions {
            selections: selections.map(Arc::new),
            ..IngestOptions::default()
        }
    }

    #[test]
    fn rule4_selection_for_each_runtime() {
        let plain = Arc::new(EffectiveSelection::default());
        let whole = Arc::new(EffectiveSelection {
            own: source(None, set(&["/w/app"], &[])),
            ..EffectiveSelection::default()
        });
        let shadowed = Arc::new(EffectiveSelection {
            shadowed_by: vec![source(Some(set(&[], &["a"])), FilterSet::default())],
            ..EffectiveSelection::default()
        });
        let read_whole = Arc::new(EffectiveSelection {
            own: source(Some(set(&["/w/app"], &[])), FilterSet::default()),
            shadowed_by: Vec::new(),
            root_read_whole: true,
        });
        let chosen = Arc::new(alone(source(Some(set(&[], &["a"])), FilterSet::default())));
        let empty = Arc::new(alone(source(
            Some(FilterSet::default()),
            FilterSet::default(),
        )));
        let selections: Selections = [
            ("rt-plain", &plain),
            ("rt-whole", &whole),
            ("rt-shadowed", &shadowed),
            ("rt-read-whole", &read_whole),
            ("rt-chosen", &chosen),
            ("rt-empty", &empty),
        ]
        .into_iter()
        .map(|(runtime, selection)| (runtime.to_owned(), Arc::clone(selection)))
        .collect();
        assert_eq!(selections.len(), 6);
        let opts = options(Some(selections));

        assert_eq!(opts.selection("rt-plain"), SelectionFor::Plain);
        assert_eq!(opts.selection("rt-whole"), SelectionFor::Whole(whole));
        assert_eq!(opts.selection("rt-shadowed"), SelectionFor::Whole(shadowed));
        assert_eq!(
            opts.selection("rt-read-whole"),
            SelectionFor::Whole(read_whole)
        );
        assert_eq!(opts.selection("rt-chosen"), SelectionFor::Selected(chosen));
        assert_eq!(opts.selection("rt-empty"), SelectionFor::Selected(empty));
        // Fail closed: a runtime with no selection reads nothing.
        assert_eq!(opts.selection("rt-missing"), SelectionFor::Nothing);
        assert_eq!(
            options(Some(Selections::default())).selection("rt-plain"),
            SelectionFor::Nothing
        );
    }

    #[test]
    fn no_selections_is_plain_for_every_runtime() {
        let opts = IngestOptions::default();
        assert!(opts.selections.is_none());
        assert_eq!(opts.selection("any"), SelectionFor::Plain);
        assert!(opts.folder_policy_is_empty("any"));
    }

    #[test]
    fn folder_policy_is_empty_only_when_plain_and_nothing_left_out() {
        let selections: Selections = [
            (
                "rt-plain".to_owned(),
                Arc::new(EffectiveSelection::default()),
            ),
            (
                "rt-chosen".to_owned(),
                Arc::new(alone(source(Some(set(&[], &["a"])), FilterSet::default()))),
            ),
            (
                "rt-whole".to_owned(),
                Arc::new(alone(source(None, set(&[], &["a"])))),
            ),
        ]
        .into_iter()
        .collect();
        let opts = options(Some(selections));
        assert!(opts.folder_policy_is_empty("rt-plain"));
        assert!(!opts.folder_policy_is_empty("rt-chosen"));
        assert!(!opts.folder_policy_is_empty("rt-whole"));
        assert!(!opts.folder_policy_is_empty("rt-missing"));

        let excluding = IngestOptions {
            exclude_cwds: folders(&["/w/private"]),
            ..opts
        };
        assert!(!excluding.folder_policy_is_empty("rt-plain"));
        let excluding_alone = IngestOptions {
            exclude_cwds: folders(&["/w/private"]),
            ..IngestOptions::default()
        };
        assert!(!excluding_alone.folder_policy_is_empty("any"));
    }

    #[test]
    fn selections_set_and_replace_one_runtime() {
        let mut selections = Selections::default();
        assert!(selections.is_empty());
        let first = Arc::new(EffectiveSelection::default());
        assert_eq!(selections.insert("rt", Arc::clone(&first)), None);
        let second = Arc::new(alone(source(Some(set(&[], &["a"])), FilterSet::default())));
        assert_eq!(selections.insert("rt", Arc::clone(&second)), Some(first));
        assert_eq!(selections.get("rt"), Some(&second));
        assert_eq!(selections.get("other"), None);
        assert_eq!(
            selections
                .iter()
                .map(|(runtime, _)| runtime)
                .collect::<Vec<_>>(),
            ["rt"]
        );
        let rebuilt = Selections::new(BTreeMap::from([("rt".to_owned(), second)]));
        assert_eq!(rebuilt, selections);
    }
}

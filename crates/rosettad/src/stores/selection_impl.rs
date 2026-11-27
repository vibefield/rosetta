//! [`StoreSelection`] over a record of stores: which sessions each store's
//! sources select, with the record's precedence: a session an earlier
//! store takes is not selected again by a later one.
//! It decides what a reload copies, never which store is read.

use std::collections::BTreeMap;

use rosetta_pipeline::Selections;
use rosetta_server::StoreSelection;

use crate::stores::Record;

/// One store's selection, by runtime id.
pub(crate) struct RecordSelection {
    selections: Selections,
}

impl RecordSelection {
    /// The selection of `store` in `record`.
    pub(crate) fn of(record: &Record, store: &str) -> Self {
        Self {
            selections: record.selections(store),
        }
    }

    /// Every store's selection, by store name.
    pub(crate) fn all(record: &Record) -> BTreeMap<String, Self> {
        record
            .stores
            .iter()
            .map(|store| (store.name.clone(), Self::of(record, &store.name)))
            .collect()
    }
}

impl StoreSelection for RecordSelection {
    fn selects(&self, runtime_id: &str, native_session_id: &str, cwd: Option<&str>) -> bool {
        self.selections
            .get(runtime_id)
            .is_some_and(|selection| selection.selects(native_session_id, cwd))
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    #[test]
    fn a_store_selects_what_its_sources_select_less_what_an_earlier_store_takes() {
        let text = r#"{"format":2,"stores":[
            {"name":"alpha","sources":[{"kind":"claude-code","include":{"sessions":["one"]}}]},
            {"name":"beta","sources":[{"kind":"claude-code","exclude":{"projects":["/w/secret"]}}]}
        ]}"#;
        let record = crate::stores::parse(
            text,
            Path::new("/r/record.json"),
            &crate::registry(),
            Path::new("/home/u"),
        )
        .unwrap();
        let runtime = record.stores[0].sources[0].runtime_id.clone();
        let all = RecordSelection::all(&record);
        let (alpha, beta) = (&all["alpha"], &all["beta"]);
        assert!(alpha.selects(&runtime, "one", Some("/w/app")));
        assert!(!alpha.selects(&runtime, "two", Some("/w/app")));
        assert!(
            !beta.selects(&runtime, "one", Some("/w/app")),
            "alpha takes it first"
        );
        assert!(beta.selects(&runtime, "two", Some("/w/app")));
        assert!(!beta.selects(&runtime, "three", Some("/w/secret/x")));
        assert!(!alpha.selects("another-runtime", "one", None));
    }
}

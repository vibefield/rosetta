use std::path::Path;
use std::sync::Arc;

use rosetta_core::IngestOp;
use rosetta_core::rows::{ProjectRow, RuntimeRow, SessionRole, SessionRow, StreamState};
use rosetta_protocol::StoreState;
use rosetta_server::{ControlError, Hub, HubConfig, StoreControl};
use rosetta_store::{Batch, Store};

use super::*;

fn record(text: &str) -> Record {
    crate::stores::parse(
        text,
        Path::new("/r/record.json"),
        &crate::registry(),
        Path::new("/home/u"),
    )
    .unwrap()
}

fn two_stores() -> Record {
    record(
        r#"{"format":2,"stores":[
            {"name":"beta","sources":[{"kind":"claude-code","include":{"sessions":["n1"]}}]},
            {"name":"alpha","sources":[]}
        ],"delete":["delta"]}"#,
    )
}

fn runtime(id: &str, data_root: &str) -> RuntimeRow {
    RuntimeRow {
        id: id.into(),
        kind: "claude-code".into(),
        data_root: data_root.into(),
        enabled: true,
        account: None,
        config: None,
        skills: None,
        versions_seen: None,
        discovered_at: 1_000,
        label: None,
        provenance: Default::default(),
    }
}

fn session(id: &str, runtime: &str, root: &str) -> SessionRow {
    SessionRow {
        id: id.into(),
        native_session_id: format!("native-{id}"),
        runtime_id: runtime.into(),
        project_id: Some("p".into()),
        cwd: Some("/w/app".into()),
        parent_session_id: (id != root).then(|| root.to_string()),
        delegation: None,
        root_session_id: root.into(),
        role: if id == root {
            SessionRole::Main
        } else {
            SessionRole::Subagent
        },
        title: Some(id.into()),
        summary: None,
        started_at: 10_000,
        updated_at: 20_000,
        activity: None,
        stream_state: StreamState::Indexed,
    }
}

/// A projection holding `sessions` of one runtime, each `(id, root)`.
fn projection(runtime_row: RuntimeRow, sessions: &[(&str, &str)]) -> Store {
    let mut store = Store::open_in_memory().unwrap();
    let runtime_id = runtime_row.id.clone();
    let mut ops = vec![
        IngestOp::Runtime(runtime_row),
        IngestOp::Project(ProjectRow {
            id: "p".into(),
            name: "p".into(),
            root_paths: vec!["/w/app".into()],
            git_repo: None,
        }),
    ];
    for (id, root) in sessions {
        ops.push(IngestOp::SessionMeta(session(id, &runtime_id, root)));
    }
    store
        .apply(&Batch {
            ops,
            ..Batch::default()
        })
        .unwrap();
    store
}

fn hub() -> Arc<Hub> {
    Arc::new(Hub::new(HubConfig::default(), 1))
}

fn names(list: &StoresResponse) -> Vec<(&str, StoreState, bool)> {
    list.stores
        .iter()
        .map(|row| (row.name.as_str(), row.state, row.named))
        .collect()
}

#[test]
fn the_list_is_of_folders_named_stores_first_then_the_rest_by_name() {
    let home = tempfile::TempDir::new().unwrap();
    let db = home.path().join("index.db");
    let root = stores_root(&db);
    for folder in [
        "alpha",
        "zeta",
        "delta",
        "gamma",
        ".deleting-old-1",
        ".legacy",
    ] {
        std::fs::create_dir_all(root.join(folder)).unwrap();
    }
    std::fs::write(root.join("a-file"), b"").unwrap();
    let stores = Stores::new(&db, two_stores(), hub());
    stores.set_life("beta", Life::Failed("its lock is held".into()));
    let list = stores.list();
    assert_eq!(list.format, 2);
    assert_eq!(
        names(&list),
        vec![
            ("beta", StoreState::Failed, true),
            ("alpha", StoreState::Starting, true),
            ("delta", StoreState::Deleting, false),
            ("gamma", StoreState::Retired, false),
            ("zeta", StoreState::Retired, false),
        ],
        "named stores in record order (one with no folder yet included), then every other \
         folder by name; dot folders and files are no stores"
    );
    assert_eq!(list.stores[0].error.as_deref(), Some("its lock is held"));
    assert_eq!(list.stores[1].error, None);
    assert_eq!(list.stores[0].sources.len(), 1);
    assert_eq!(list.stores[0].sources[0].kind, "claude-code");
    assert_eq!(list.stores[0].sources[0].root, None);
    assert_eq!(list.stores[0].sources[0].state, StoreSourceState::Active);
    assert!(list.stores[3].sources.is_empty());
    assert!(
        list.stores
            .iter()
            .all(|row| row.bytes.is_none() && !row.canonical_ready)
    );
    assert_eq!(list.legacy, None);
    assert_eq!(list.split, None);
    assert_eq!(Stores::retired(&root, &two_stores()), vec!["gamma", "zeta"]);
}

#[test]
fn a_record_of_one_store_lists_the_home_store_alone() {
    let home = tempfile::TempDir::new().unwrap();
    let db = home.path().join("index.db");
    std::fs::create_dir_all(stores_root(&db).join("stray")).unwrap();
    let format1 = record(r#"{"format":1,"enabled_kinds":["claude-code"]}"#);
    let stores = Stores::new(&db, format1, hub());
    let list = stores.list();
    assert_eq!(list.format, 1);
    assert_eq!(names(&list), vec![(HOME_STORE, StoreState::Starting, true)]);
    assert!(stores.sessions(HOME_STORE, None, 10).is_ok());
    assert!(matches!(
        stores.sessions("stray", None, 10),
        Err(ControlError::NotFound(_))
    ));
}

#[test]
fn a_store_serving_reads_live_with_what_it_holds() {
    let home = tempfile::TempDir::new().unwrap();
    let db = home.path().join("index.db");
    let hub = hub();
    hub.set_stores(vec!["beta".into(), "alpha".into()]);
    let held = projection(runtime("rt1", "~/.claude"), &[("s1", "s1"), ("s1c", "s1")]);
    hub.warm_store("alpha", held.conn()).unwrap();
    let stores = Stores::new(&db, two_stores(), hub.clone());
    stores.serve(
        "alpha",
        Served {
            projection: Arc::new(ProjectionReader::file(db.clone())),
            search: Arc::new(rosetta_search::Fts5SidecarSearch::new(db.clone())),
            health: None,
            footprint: None,
        },
    );
    let list = stores.list();
    let alpha = &list.stores[1];
    assert_eq!(alpha.name, "alpha");
    assert_eq!(alpha.state, StoreState::Live);
    assert_eq!(alpha.sessions, 1, "top-level sessions it owns");
    assert!(alpha.canonical_ready);
}

#[test]
fn a_store_answers_the_top_level_sessions_it_owns_by_session_id_in_pages() {
    let home = tempfile::TempDir::new().unwrap();
    let db = home.path().join("index.db");
    let hub = hub();
    hub.set_stores(vec!["beta".into(), "alpha".into()]);
    let beta = projection(runtime("rt1", "~/.claude"), &[("s2", "s2")]);
    let alpha = projection(
        runtime("rt2", "/srv/agents/claude"),
        &[("s3", "s3"), ("s1", "s1"), ("s1c", "s1"), ("s2", "s2")],
    );
    hub.warm_store("beta", beta.conn()).unwrap();
    hub.warm_store("alpha", alpha.conn()).unwrap();
    let stores = Stores::new(&db, two_stores(), hub);

    let first = stores.sessions("alpha", None, 1).unwrap();
    assert_eq!(first.name, "alpha");
    let ids: Vec<&str> = first
        .sessions
        .iter()
        .map(|s| s.session_id.as_str())
        .collect();
    assert_eq!(
        ids,
        ["s1"],
        "ordered by session id; s1c is a child, s2 is beta's"
    );
    let row = &first.sessions[0];
    assert_eq!(row.kind, "claude-code");
    assert_eq!(row.root.as_deref(), Some("/srv/agents/claude"));
    assert_eq!(row.runtime_id, "rt2");
    assert_eq!(row.native_session_id, "native-s1");
    assert_eq!(row.cwd.as_deref(), Some("/w/app"));
    assert_eq!((row.first_at, row.last_at), (Some(10_000), Some(20_000)));
    assert_eq!(row.bytes, None);
    let next = first.next.expect("one more page");
    let second = stores.sessions("alpha", Some(&next), 5_000).unwrap();
    let ids: Vec<&str> = second
        .sessions
        .iter()
        .map(|s| s.session_id.as_str())
        .collect();
    assert_eq!(ids, ["s3"]);
    assert_eq!(second.next, None);

    let beta = stores.sessions("beta", None, 10).unwrap();
    assert_eq!(beta.sessions.len(), 1);
    assert_eq!(beta.sessions[0].session_id, "s2");
    assert_eq!(beta.sessions[0].root, None, "the kind's own root");

    for limit in [0, 5_001] {
        assert!(matches!(
            stores.sessions("alpha", None, limit),
            Err(ControlError::Invalid(_))
        ));
    }
    for cursor in ["s1", "after:", ""] {
        assert!(matches!(
            stores.sessions("alpha", Some(cursor), 10),
            Err(ControlError::Invalid(_))
        ));
    }
    assert!(matches!(
        stores.sessions("nobody", None, 10),
        Err(ControlError::NotFound(_))
    ));
}

#[test]
fn reload_and_delete_refuse_while_the_record_cannot_be_read() {
    // The record's path (`/r/record.json`) holds no file: a reload refuses it
    // (400) and a delete cannot prove the record no longer names the store
    // (409). Neither changes anything.
    let home = tempfile::TempDir::new().unwrap();
    let stores = Stores::new(&home.path().join("index.db"), two_stores(), hub());
    assert!(matches!(
        stores.reload(Duration::from_secs(2)),
        Err(ControlError::Invalid(_))
    ));
    assert!(matches!(
        stores.delete("alpha"),
        Err(ControlError::Conflict(_))
    ));
}

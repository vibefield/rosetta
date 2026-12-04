//! The member sweep over a projection the store itself wrote: members of
//! every kind are placed and named the way ingestion places and names them
//! (attachments, an oversized text, a captured page, a canonical document
//! that names more), then the sweep keeps what something names and removes
//! the rest. Every byte here is synthesized; nothing is decoded.

use std::path::Path;

use rosetta_core::assets::ImageVariant;
use rosetta_core::html_artifacts::{
    HTML_MEDIA_TYPE, HtmlArtifactAvailability, HtmlArtifactContent, HtmlArtifactPublication,
    identity,
};
use rosetta_core::rows::{
    MessageKind, MessageRow, ProjectRow, RuntimeRow, SessionRole, SessionRow, StreamState,
};
use rosetta_core::timeline::{
    AttachmentKind, AttachmentRef, AttachmentSource, INLINE_TEXT_MAX_BYTES,
};
use rosetta_core::{IngestOp, ProjectionAsset};
use rosetta_store::{Batch, Store, StoreError, assets};

const TEXT: &str = "text/plain; charset=utf-8";
const DOCUMENT: &str = "application/vnd.rosetta.canonical-document+json";

fn runtime_and_project() -> Vec<IngestOp> {
    vec![
        IngestOp::Runtime(RuntimeRow {
            id: "rt1".into(),
            kind: "claude-code".into(),
            data_root: "/fixture/runtime".into(),
            enabled: true,
            account: None,
            config: None,
            skills: None,
            versions_seen: None,
            discovered_at: 1_000,
            label: None,
            provenance: Default::default(),
        }),
        IngestOp::Project(ProjectRow {
            id: "p1".into(),
            name: "rosetta".into(),
            root_paths: vec!["/w/rosetta".into()],
            git_repo: None,
        }),
    ]
}

fn session(id: &str) -> IngestOp {
    IngestOp::SessionMeta(SessionRow {
        id: id.into(),
        native_session_id: format!("native-{id}"),
        runtime_id: "rt1".into(),
        project_id: Some("p1".into()),
        cwd: Some("/w/rosetta".into()),
        parent_session_id: None,
        delegation: None,
        root_session_id: id.into(),
        role: SessionRole::Main,
        title: None,
        summary: None,
        started_at: 10_000,
        updated_at: 10_000,
        activity: None,
        stream_state: StreamState::Streaming,
    })
}

/// A user prompt of `session` with `text` and one attachment per member.
/// A text past the inline limit becomes a text member of its own.
fn prompt(
    session: &str,
    timeline_id: &str,
    ordinal: i64,
    text: String,
    members: &[(AttachmentKind, &ProjectionAsset)],
) -> Vec<IngestOp> {
    let attachments = members
        .iter()
        .enumerate()
        .map(|(at, (kind, member))| {
            let asset = member.reference();
            let mut attachment = AttachmentRef::new(
                format!("{timeline_id}-{at}"),
                *kind,
                AttachmentSource::Asset {
                    asset: asset.clone(),
                },
            );
            attachment.media_type = Some(asset.media_type);
            attachment.byte_len = Some(asset.byte_len);
            attachment
        })
        .collect();
    IngestOp::project_message(MessageRow {
        timeline_id: timeline_id.into(),
        session_id: session.into(),
        ordinal,
        kind: MessageKind::User,
        subtype: None,
        uuid: None,
        parent_uuid: None,
        ts: Some(3_600_000 + ordinal * 1000),
        model: None,
        effort: None,
        content: Some(text),
        tool: None,
        attachments,
        citations: Vec::new(),
        group: None,
        response: None,
        block_index: None,
        branch_tool_id: None,
        usage: None,
        agent_version: None,
        src_cursor: None,
        src_offset: None,
    })
}

/// A page `session` published and its capture, which names `page`.
fn published_page(session: &str, page: &ProjectionAsset, at: u64) -> Vec<IngestOp> {
    let publication = HtmlArtifactPublication {
        id: identity(&["publication", session]),
        artifact_id: identity(&["artifact", session]),
        session_id: session.into(),
        timeline_id: format!("{session}-page"),
        title: "review".into(),
        filename: "review.html".into(),
        path: Some("/tmp/review.html".into()),
        url: None,
        native_id: None,
        version: None,
        published_at: Some(at as i64),
        source_offset: at,
        description: None,
        dropped_files: Some(0),
        icon: None,
    };
    vec![
        IngestOp::HtmlArtifact(publication),
        IngestOp::ProjectionAsset {
            asset: page.clone(),
        },
        IngestOp::HtmlArtifactContent(HtmlArtifactContent {
            session_id: session.into(),
            source_offset: at,
            path: Some("/tmp/review.html".into()),
            availability: HtmlArtifactAvailability::Captured,
            captured_at: Some(at as i64),
            recovered_from: None,
            asset: Some(page.reference()),
        }),
    ]
}

/// A leading `ftyp` box and a `moov` header: what the store accepts as a
/// video of that brand.
fn video(major: &[u8; 4]) -> Vec<u8> {
    let mut bytes = 20_u32.to_be_bytes().to_vec();
    bytes.extend_from_slice(b"ftyp");
    bytes.extend_from_slice(major);
    bytes.extend_from_slice(&[0, 0, 2, 0]);
    bytes.extend_from_slice(major);
    bytes.extend_from_slice(b"\0\0\0\x08moov");
    bytes
}

/// One member of each kind, its bytes marked by `tag`.
struct Kinds {
    png: ProjectionAsset,
    mp4: ProjectionAsset,
    mov: ProjectionAsset,
    pdf: ProjectionAsset,
    txt: ProjectionAsset,
    html: ProjectionAsset,
}

impl Kinds {
    fn new(tag: &str) -> Self {
        let member = |media_type: &str, bytes: Vec<u8>| {
            ProjectionAsset::new(media_type, bytes).expect("a member type")
        };
        let mut mp4 = video(b"isom");
        mp4.extend_from_slice(tag.as_bytes());
        let mut mov = video(b"qt  ");
        mov.extend_from_slice(tag.as_bytes());
        Self {
            png: member(
                "image/png",
                [&b"\x89PNG\r\n\x1a\n"[..], tag.as_bytes()].concat(),
            ),
            mp4: member("video/mp4", mp4),
            mov: member("video/quicktime", mov),
            pdf: member("application/pdf", format!("%PDF-1.7 {tag}").into_bytes()),
            txt: member(TEXT, format!("an attached note, {tag}").into_bytes()),
            html: member(HTML_MEDIA_TYPE, format!("<h1>{tag}</h1>").into_bytes()),
        }
    }

    /// Every member but the page, as a prompt's attachments.
    fn attachments(&self) -> Vec<(AttachmentKind, &ProjectionAsset)> {
        vec![
            (AttachmentKind::Image, &self.png),
            (AttachmentKind::Video, &self.mp4),
            (AttachmentKind::Video, &self.mov),
            (AttachmentKind::Document, &self.pdf),
            (AttachmentKind::File, &self.txt),
        ]
    }

    /// Each member placed as ingestion places it, the page included.
    fn placed(&self) -> Vec<IngestOp> {
        [
            &self.png, &self.mp4, &self.mov, &self.pdf, &self.txt, &self.html,
        ]
        .into_iter()
        .map(|asset| IngestOp::ProjectionAsset {
            asset: asset.clone(),
        })
        .collect()
    }

    fn names(&self) -> Vec<String> {
        [
            &self.png, &self.mp4, &self.mov, &self.pdf, &self.txt, &self.html,
        ]
        .into_iter()
        .map(|asset| asset.file_name().unwrap())
        .collect()
    }
}

/// A canonical document that names `inner` by URL, as a tool's structured
/// result names its resources.
fn document_naming(inner: &ProjectionAsset) -> ProjectionAsset {
    let body = serde_json::json!({
        "type": "inline", "title": "report", "summary": null, "blocks": [],
        "resources": [{ "type": "asset", "asset": inner.reference() }],
    });
    ProjectionAsset::new(DOCUMENT, serde_json::to_vec(&body).unwrap()).unwrap()
}

fn apply(store: &mut Store, ops: Vec<IngestOp>) {
    store
        .apply(&Batch {
            ops,
            ..Batch::default()
        })
        .unwrap();
}

fn on_disk(projection: &Path, name: &str) -> bool {
    assets::asset_root(projection).join(name).is_file()
}

fn text_member(ops: &[IngestOp]) -> String {
    ops.iter()
        .find_map(|op| match op {
            IngestOp::ProjectionAsset { asset } if asset.media_type == TEXT => asset.file_name(),
            _ => None,
        })
        .expect("an oversized text becomes a member")
}

#[test]
fn every_kind_something_names_stays_and_every_kind_nothing_names_goes() {
    let directory = tempfile::tempdir().unwrap();
    let projection = directory.path().join("rosetta.sqlite");
    let mut store = Store::open(&projection).unwrap();
    let mut ops = runtime_and_project();
    ops.push(session("s1"));
    apply(&mut store, ops);

    let named = Kinds::new("named");
    let unnamed = Kinds::new("unnamed");
    // A document a row names, and a picture only that document names.
    let inner =
        ProjectionAsset::new("image/webp", b"RIFF\x04\0\0\0WEBPVP8L inner".to_vec()).unwrap();
    let document = document_naming(&inner);
    let unnamed_document = document_naming(&unnamed.png);

    let mut ops = named.placed();
    ops.extend(unnamed.placed());
    for asset in [&inner, &document, &unnamed_document] {
        ops.push(IngestOp::ProjectionAsset {
            asset: asset.clone(),
        });
    }
    let mut attachments = named.attachments();
    attachments.push((AttachmentKind::File, &document));
    let long = "a long prose ".repeat(INLINE_TEXT_MAX_BYTES / 8);
    let message = prompt("s1", "m1", 0, long, &attachments);
    let long_text = text_member(&message);
    ops.extend(message);
    ops.extend(published_page("s1", &named.html, 100));
    apply(&mut store, ops);

    // Rendition caches: the named picture's current one stays; one of a
    // picture nothing names and one of an old recipe go.
    let root = assets::asset_root(&projection);
    let kept_cache = ImageVariant::Tile.file_name(&named.png.digest);
    let orphan_cache = ImageVariant::Tile.file_name(&unnamed.png.digest);
    let stale_cache = format!("{}.image-v0-tile.webp", named.png.digest);
    // Never a member: another file type, a tempfile, a folder.
    let other = format!("{}.webm", "f".repeat(64));
    let tempfile = ".rosetta-asset-in-flight".to_string();
    for name in [&kept_cache, &orphan_cache, &stale_cache, &other, &tempfile] {
        std::fs::write(root.join(name), b"fixture").unwrap();
    }
    std::fs::create_dir_all(root.join(".live-images-v1/abc")).unwrap();

    let mut keep = named.names();
    keep.extend([
        inner.file_name().unwrap(),
        document.file_name().unwrap(),
        long_text,
        kept_cache,
        other,
        tempfile,
    ]);
    let mut gone = unnamed.names();
    gone.extend([
        unnamed_document.file_name().unwrap(),
        orphan_cache,
        stale_cache,
    ]);
    for name in keep.iter().chain(&gone) {
        assert!(on_disk(&projection, name), "{name} was never placed");
    }

    let removed = assets::prune_unreferenced_members(store.conn(), &projection).unwrap();
    for name in &keep {
        assert!(on_disk(&projection, name), "{name} was removed");
    }
    for name in &gone {
        assert!(!on_disk(&projection, name), "{name} was kept");
    }
    assert_eq!(removed, gone.len() as u64);
    assert!(root.join(".live-images-v1/abc").is_dir());
    assert_eq!(
        assets::prune_unreferenced_members(store.conn(), &projection).unwrap(),
        0,
        "a second sweep finds nothing more"
    );
}

#[test]
fn a_named_document_that_cannot_be_read_whole_defers_the_whole_sweep() {
    let directory = tempfile::tempdir().unwrap();
    let projection = directory.path().join("rosetta.sqlite");
    let mut store = Store::open(&projection).unwrap();
    let mut ops = runtime_and_project();
    ops.push(session("s1"));
    apply(&mut store, ops);

    let inner = ProjectionAsset::new("application/pdf", b"%PDF-1.7 inner".to_vec()).unwrap();
    let document = document_naming(&inner);
    let unnamed = Kinds::new("unnamed");
    let mut ops = unnamed.placed();
    for asset in [&inner, &document] {
        ops.push(IngestOp::ProjectionAsset {
            asset: asset.clone(),
        });
    }
    ops.extend(prompt(
        "s1",
        "m1",
        0,
        "see the report".into(),
        &[(AttachmentKind::File, &document)],
    ));
    apply(&mut store, ops);
    let root = assets::asset_root(&projection);
    let document_name = document.file_name().unwrap();
    let stale_cache = format!("{}.image-v0-tile.webp", unnamed.png.digest);
    std::fs::write(root.join(&stale_cache), b"fixture").unwrap();
    let mut everything = unnamed.names();
    everything.extend([inner.file_name().unwrap(), stale_cache]);

    // Its bytes changed: it fails its hash.
    std::fs::write(root.join(&document_name), b"{\"blocks\": []}").unwrap();
    let error = assets::prune_unreferenced_members(store.conn(), &projection).unwrap_err();
    assert!(matches!(error, StoreError::AssetInvalid { .. }), "{error}");
    for name in &everything {
        assert!(
            on_disk(&projection, name),
            "{name} was removed by a deferred sweep"
        );
    }

    // It is gone.
    std::fs::remove_file(root.join(&document_name)).unwrap();
    assert!(assets::prune_unreferenced_members(store.conn(), &projection).is_err());
    for name in &everything {
        assert!(
            on_disk(&projection, name),
            "{name} was removed by a deferred sweep"
        );
    }

    // A folder stands where it was.
    std::fs::create_dir(root.join(&document_name)).unwrap();
    assert!(assets::prune_unreferenced_members(store.conn(), &projection).is_err());
    for name in &everything {
        assert!(
            on_disk(&projection, name),
            "{name} was removed by a deferred sweep"
        );
    }
}

#[test]
fn a_purge_then_the_sweep_leaves_no_member_of_the_purged_session() {
    let directory = tempfile::tempdir().unwrap();
    let projection = directory.path().join("rosetta.sqlite");
    let mut store = Store::open(&projection).unwrap();
    let mut ops = runtime_and_project();
    ops.extend([session("s1"), session("s2")]);
    apply(&mut store, ops);

    let kept = Kinds::new("kept");
    let moved = Kinds::new("moved");
    // One picture both sessions attach: it stays with the session that stays.
    let shared = ProjectionAsset::new("image/gif", b"GIF89a shared".to_vec()).unwrap();
    let mut ops = kept.placed();
    ops.extend(moved.placed());
    ops.push(IngestOp::ProjectionAsset {
        asset: shared.clone(),
    });
    let mut kept_attachments = kept.attachments();
    kept_attachments.push((AttachmentKind::Image, &shared));
    let kept_prompt = prompt(
        "s1",
        "s1-m1",
        0,
        "kept prose ".repeat(INLINE_TEXT_MAX_BYTES / 8),
        &kept_attachments,
    );
    let kept_text = text_member(&kept_prompt);
    ops.extend(kept_prompt);
    let mut moved_attachments = moved.attachments();
    moved_attachments.push((AttachmentKind::Image, &shared));
    let moved_prompt = prompt(
        "s2",
        "s2-m1",
        0,
        "moved prose ".repeat(INLINE_TEXT_MAX_BYTES / 8),
        &moved_attachments,
    );
    let moved_text = text_member(&moved_prompt);
    ops.extend(moved_prompt);
    ops.extend(published_page("s1", &kept.html, 100));
    ops.extend(published_page("s2", &moved.html, 200));
    apply(&mut store, ops);
    assert_eq!(
        assets::prune_unreferenced_members(store.conn(), &projection).unwrap(),
        0,
        "both sessions name every member"
    );

    let purged = store.purge_sessions(&["s2".to_string()]).unwrap();
    assert!(purged.sessions.contains("s2"));
    let mut gone = moved.names();
    gone.push(moved_text);
    for name in &gone {
        assert!(
            on_disk(&projection, name),
            "the purge itself removes no member: {name}"
        );
    }
    let removed = assets::prune_unreferenced_members(store.conn(), &projection).unwrap();
    assert_eq!(removed, gone.len() as u64);
    for name in &gone {
        assert!(
            !on_disk(&projection, name),
            "{name} of the purged session was kept"
        );
    }
    let mut keep = kept.names();
    keep.extend([kept_text, shared.file_name().unwrap()]);
    for name in &keep {
        assert!(
            on_disk(&projection, name),
            "{name} of the session that stays was removed"
        );
    }
}

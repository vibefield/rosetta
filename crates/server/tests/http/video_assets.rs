//! Recorded video members on the asset route. A sent MP4 or MOV is one
//! content-addressed member, served like any other, whole or by one byte
//! range: its own media type, immutable, checked against its digest once and
//! remembered by its file stamp, and never an image.
use super::*;
use rosetta_core::assets::ImageVariant;
use rosetta_core::timeline::AssetRef;
use rosetta_server::http::members::{TRUST_AFTER, VerifiedMembers};
use std::collections::BTreeSet;
use std::time::{Duration, SystemTime};

const IMMUTABLE: &str = "private, max-age=31536000, immutable";
/// The byte ranges every reader of a member is held to.
const RANGES: &str = include_str!("../fixtures/ranges.json");

/// A leading `ftyp` box (size 24: major brand, minor version, two compatible
/// brands), then `padding` bytes that differ along the file, so a truncated
/// or reordered body cannot compare equal.
fn video(major: &[u8; 4], padding: usize) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(24 + padding);
    bytes.extend_from_slice(&24_u32.to_be_bytes());
    bytes.extend_from_slice(b"ftyp");
    bytes.extend_from_slice(major);
    bytes.extend_from_slice(&[0, 0, 2, 0]);
    bytes.extend_from_slice(b"isomiso2");
    bytes.extend((0..padding).map(|index| (index % 251) as u8 ^ (index >> 16) as u8));
    bytes
}

/// A video member, materialized by the store as ingestion would.
fn record(h: &mut Harness, media_type: &str, bytes: &[u8]) -> AssetRef {
    let asset = ProjectionAsset::new(media_type, bytes.to_vec()).unwrap();
    let reference = asset.reference();
    reference.validate().unwrap();
    h.store
        .apply(&Batch {
            ops: vec![IngestOp::ProjectionAsset { asset }],
            ..Batch::default()
        })
        .unwrap();
    reference
}

async fn fetch(
    h: &Harness,
    url: &str,
    headers: &[(&str, &str)],
) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    send(&h.app, "GET", url, headers).await
}

async fn send(
    app: &Router,
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let mut request = Request::builder().method(method).uri(url);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let response = app
        .clone()
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec();
    (status, headers, bytes)
}

fn files(h: &Harness) -> BTreeSet<String> {
    std::fs::read_dir(rosetta_store::assets::asset_root(&h.db))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect()
}

fn assert_video_headers(headers: &axum::http::HeaderMap, media_type: &str) {
    assert_eq!(headers["content-type"], media_type);
    assert_eq!(headers["x-content-type-options"], "nosniff");
    assert_eq!(headers["cache-control"], IMMUTABLE);
}

#[tokio::test]
async fn an_mp4_member_past_the_image_limit_is_served_whole() {
    let mut h = harness();
    // Past 32 MiB, the largest image the codec reads: no image limit applies.
    let source = video(b"isom", rosetta_media::MAX_INPUT_BYTES + 4096);
    assert!(source.len() > 32 * 1024 * 1024);
    let member = record(&mut h, "video/mp4", &source);
    assert!(member.url.ends_with(".mp4"), "{}", member.url);
    assert_eq!(member.byte_len, source.len() as u64);

    let (status, headers, bytes) = fetch(&h, &member.url, &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_video_headers(&headers, "video/mp4");
    assert_eq!(bytes.len(), source.len());
    assert!(bytes == source, "the body is exactly the stored bytes");
    assert_eq!(
        files(&h),
        BTreeSet::from([format!("{}.mp4", member.digest)]),
        "serving a video writes nothing beside it"
    );
}

#[tokio::test]
async fn a_mov_member_is_quicktime_and_a_range_request_gets_that_range() {
    let mut h = harness();
    let source = video(b"qt  ", 70_000);
    let member = record(&mut h, "video/quicktime", &source);
    assert!(member.url.ends_with(".mov"), "{}", member.url);

    let (status, headers, bytes) = fetch(&h, &member.url, &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_video_headers(&headers, "video/quicktime");
    assert_eq!(bytes, source);

    // A player's ranged ask is answered with exactly that range, so a video
    // seeks without its whole file.
    let (status, headers, bytes) = fetch(&h, &member.url, &[("range", "bytes=0-99")]).await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_video_headers(&headers, "video/quicktime");
    assert_eq!(
        headers["content-range"],
        format!("bytes 0-99/{}", source.len()).as_str()
    );
    assert_eq!(bytes, &source[..100]);

    // The same bytes under the other container's name are another member,
    // and this projection has none.
    let (status, ..) = fetch(&h, &format!("/api/assets/{}.mp4", member.digest), &[]).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn an_image_variant_of_a_video_member_is_a_bad_request() {
    let mut h = harness();
    let members = [
        record(&mut h, "video/mp4", &video(b"isom", 4096)),
        record(&mut h, "video/quicktime", &video(b"qt  ", 4096)),
    ];
    let before = files(&h);
    assert_eq!(before.len(), 2);
    let variants = [
        ImageVariant::Rail,
        ImageVariant::Tile,
        ImageVariant::Tile2x,
        ImageVariant::Preview,
        ImageVariant::Full,
    ];
    for member in &members {
        // Every real variant, with and without the recipe version and a
        // retry: the handler refuses the member for what it is.
        for variant in variants {
            for suffix in ["", "&v=1", "&v=1&retry=1", "&v=999"] {
                let url = format!("{}?image={}{suffix}", member.url, variant.name());
                let (status, _, body) = fetch(&h, &url, &[]).await;
                assert_eq!(status, StatusCode::BAD_REQUEST, "{url}");
                let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(body["error"]["code"], "bad_request", "{url}");
                assert_eq!(
                    body["error"]["message"], "this asset is not an image",
                    "{url}"
                );
            }
        }
        // A name that is no variant at all is a bad request on any member.
        for variant in ["thumb", ""] {
            let url = format!("{}?image={variant}", member.url);
            assert_eq!(
                fetch(&h, &url, &[]).await.0,
                StatusCode::BAD_REQUEST,
                "{url}"
            );
        }
        // The member itself is still served.
        assert_eq!(fetch(&h, &member.url, &[]).await.0, StatusCode::OK);
    }
    assert_eq!(files(&h), before, "no rendition is made for a video");
}

#[tokio::test]
async fn a_video_name_the_route_does_not_map_is_not_found() {
    let mut h = harness();
    let source = video(b"isom", 4096);
    let member = record(&mut h, "video/mp4", &source);
    let root = rosetta_store::assets::asset_root(&h.db);
    // Even with the file on disk under that name, WebM is no member type.
    for extension in ["webm", "mkv", "m4v", "MP4", "mp4.webm"] {
        let name = format!("{}.{extension}", member.digest);
        std::fs::write(root.join(&name), &source).unwrap();
        let (status, ..) = fetch(&h, &format!("/api/assets/{name}"), &[]).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{name}");
    }
    // A mapped name with no member behind it.
    let absent = format!("/api/assets/{}.mp4", "0".repeat(64));
    assert_eq!(fetch(&h, &absent, &[]).await.0, StatusCode::NOT_FOUND);
    assert_eq!(fetch(&h, &member.url, &[]).await.0, StatusCode::OK);
}

#[tokio::test]
async fn a_video_member_whose_bytes_changed_is_refused() {
    let mut h = harness();
    let root = rosetta_store::assets::asset_root(&h.db);
    for (media_type, major) in [("video/mp4", b"isom"), ("video/quicktime", b"qt  ")] {
        let source = video(major, 4096);
        let member = record(&mut h, media_type, &source);
        let path = root.join(member.url.strip_prefix("/api/assets/").unwrap());
        assert_eq!(fetch(&h, &member.url, &[]).await.0, StatusCode::OK);

        // Same length and still a video by its header; then a shorter file.
        let mut flipped = source.clone();
        *flipped.last_mut().unwrap() ^= 1;
        for corrupt in [flipped.as_slice(), &source[..source.len() - 1]] {
            std::fs::write(&path, corrupt).unwrap();
            let (status, headers, bytes) = fetch(&h, &member.url, &[]).await;
            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{media_type}");
            assert_ne!(
                headers.get("content-type").and_then(|v| v.to_str().ok()),
                Some(media_type)
            );
            assert!(
                bytes != corrupt,
                "the changed bytes are never sent ({media_type})"
            );
        }

        // The recorded bytes verify again once they are back.
        std::fs::write(&path, &source).unwrap();
        let (status, _, bytes) = fetch(&h, &member.url, &[]).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(bytes, source);
    }
}

const HOUR: Duration = Duration::from_secs(3_600);

/// The six headers of a member's 200 or 206: its type, `nosniff`, immutable,
/// `Accept-Ranges`, its digest as a strong ETag, and the body's length.
fn assert_member_headers(
    headers: &axum::http::HeaderMap,
    media_type: &str,
    digest: &str,
    length: usize,
) {
    assert_video_headers(headers, media_type);
    assert_eq!(headers["accept-ranges"], "bytes");
    assert_eq!(headers["etag"], format!("\"{digest}\"").as_str());
    assert_eq!(headers["content-length"], length.to_string().as_str());
}

/// A router over the harness's projection whose member checks read a clock
/// `ahead` of now, and the map of those checks, to count its hashes.
fn app_with_clock(h: &Harness, ahead: Duration) -> (Router, Arc<VerifiedMembers>) {
    let members = Arc::new(VerifiedMembers::with_clock(
        TRUST_AFTER,
        Arc::new(move || SystemTime::now() + ahead),
    ));
    let mut state = AppState::with_search(h.hub.clone(), h.db.clone(), Arc::new(h.search.clone()));
    state.members = members.clone();
    (router(state), members)
}

fn member_path(h: &Harness, member: &AssetRef) -> std::path::PathBuf {
    rosetta_store::assets::asset_root(&h.db).join(member.url.strip_prefix("/api/assets/").unwrap())
}

#[tokio::test]
async fn every_fixture_range_is_answered_as_written() {
    let fixture: serde_json::Value = serde_json::from_str(RANGES).unwrap();
    let len = fixture["member_len"].as_u64().unwrap() as usize;
    let mut h = harness();
    let source = video(b"isom", len - 24);
    assert_eq!(source.len(), len);
    let member = record(&mut h, "video/mp4", &source);
    let cases = fixture["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 8);
    for case in cases {
        let range = case["range"].as_str().unwrap();
        let (status, headers, body) = fetch(&h, &member.url, &[("range", range)]).await;
        assert_eq!(
            u64::from(status.as_u16()),
            case["status"].as_u64().unwrap(),
            "{range}"
        );
        assert_eq!(
            headers
                .get("content-range")
                .map(|value| value.to_str().unwrap()),
            case["content_range"].as_str(),
            "{range}"
        );
        match status {
            StatusCode::PARTIAL_CONTENT => {
                let first = case["first"].as_u64().unwrap() as usize;
                let last = case["last"].as_u64().unwrap() as usize;
                assert_member_headers(&headers, "video/mp4", &member.digest, last - first + 1);
                assert!(body == source[first..=last], "{range}");
            }
            StatusCode::OK => {
                assert_member_headers(&headers, "video/mp4", &member.digest, len);
                assert!(body == source, "{range}");
            }
            StatusCode::RANGE_NOT_SATISFIABLE => {
                let error: serde_json::Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(error["error"]["code"], "bad_request", "{range}");
                assert_ne!(headers["content-type"], "video/mp4", "{range}");
                assert_eq!(headers["accept-ranges"], "bytes", "{range}");
            }
            other => panic!("{range}: {other}"),
        }
    }
}

#[tokio::test]
async fn head_answers_the_headers_and_no_body() {
    let mut h = harness();
    let source = video(b"isom", 976);
    let member = record(&mut h, "video/mp4", &source);

    let (status, headers, body) = send(&h.app, "HEAD", &member.url, &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_member_headers(&headers, "video/mp4", &member.digest, 1000);
    assert!(headers.get("content-range").is_none());
    assert!(body.is_empty());

    let (status, headers, body) =
        send(&h.app, "HEAD", &member.url, &[("range", "bytes=-100")]).await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_member_headers(&headers, "video/mp4", &member.digest, 100);
    assert_eq!(headers["content-range"], "bytes 900-999/1000");
    assert!(body.is_empty());

    let (status, headers, body) =
        send(&h.app, "HEAD", &member.url, &[("range", "bytes=1000-")]).await;
    assert_eq!(status, StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(headers["content-range"], "bytes */1000");
    assert!(body.is_empty());
}

#[tokio::test]
async fn if_range_honours_the_range_only_for_the_members_strong_etag() {
    let fixture: serde_json::Value = serde_json::from_str(RANGES).unwrap();
    let mut h = harness();
    let source = video(b"isom", 976);
    let member = record(&mut h, "video/mp4", &source);
    let etag = format!("\"{}\"", member.digest);
    let rows = fixture["if_range"].as_array().unwrap();
    assert_eq!(rows.len(), 3);
    for row in rows {
        let validator = match row["value"].as_str().unwrap() {
            "strong" => etag.clone(),
            "other" => format!("\"{}\"", "0".repeat(64)),
            "date" => "Wed, 21 Oct 2015 07:28:00 GMT".to_owned(),
            other => panic!("an If-Range row this test does not know: {other}"),
        };
        let (status, headers, body) = fetch(
            &h,
            &member.url,
            &[("range", "bytes=0-1"), ("if-range", &validator)],
        )
        .await;
        if row["honoured"].as_bool().unwrap() {
            assert_eq!(status, StatusCode::PARTIAL_CONTENT, "{validator}");
            assert_eq!(headers["content-range"], "bytes 0-1/1000");
            assert_eq!(body, &source[..2]);
        } else {
            assert_eq!(status, StatusCode::OK, "{validator}");
            assert!(headers.get("content-range").is_none());
            assert!(body == source, "{validator}");
        }
    }
    // A weak form of the member's own tag is no strong match.
    let (status, _, body) = fetch(
        &h,
        &member.url,
        &[("range", "bytes=0-1"), ("if-range", &format!("W/{etag}"))],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body == source);
}

#[tokio::test]
async fn if_none_match_answers_not_modified() {
    let mut h = harness();
    let source = video(b"isom", 4096);
    let member = record(&mut h, "video/mp4", &source);
    let etag = format!("\"{}\"", member.digest);
    let weak = format!("W/{etag}");
    for headers in [
        vec![("if-none-match", etag.as_str())],
        vec![("if-none-match", weak.as_str())],
        vec![("if-none-match", "*")],
        // A match is answered before any range.
        vec![("if-none-match", etag.as_str()), ("range", "bytes=0-1")],
        vec![("if-none-match", etag.as_str()), ("range", "bytes=999999-")],
    ] {
        let (status, answer, body) = fetch(&h, &member.url, &headers).await;
        assert_eq!(status, StatusCode::NOT_MODIFIED, "{headers:?}");
        assert_eq!(answer["etag"], etag.as_str());
        assert!(answer.get("content-range").is_none());
        assert!(body.is_empty());
    }
    let (status, _, body) = fetch(&h, &member.url, &[("if-none-match", "\"another\"")]).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body == source);
}

#[tokio::test]
async fn the_last_4_kib_of_a_64_mib_member_are_read_without_hashing_it_again() {
    let mut h = harness();
    let len = 64 * 1024 * 1024;
    let source = video(b"isom", len - 24);
    let member = record(&mut h, "video/mp4", &source);
    // A clock an hour on: the member's times are settled at every check.
    let (app, members) = app_with_clock(&h, HOUR);

    // Its first read checks the whole member once.
    let (status, headers, body) = send(&app, "GET", &member.url, &[("range", "bytes=-4096")]).await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        headers["content-range"],
        format!("bytes {}-{}/{len}", len - 4096, len - 1).as_str()
    );
    assert_member_headers(&headers, "video/mp4", &member.digest, 4096);
    assert!(body == source[len - 4096..]);
    assert_eq!(members.hashes(), 1);

    // Every read after it, the last 4 KiB again or a seek anywhere, reads
    // only the range it asks: the member is not hashed again.
    let tail = format!("bytes={}-", len - 4096);
    let middle = format!("bytes={}-{}", len / 2, len / 2 + 4095);
    for (range, first) in [
        ("bytes=-4096", len - 4096),
        (tail.as_str(), len - 4096),
        (middle.as_str(), len / 2),
        ("bytes=0-4095", 0),
    ] {
        let (status, headers, body) = send(&app, "GET", &member.url, &[("range", range)]).await;
        assert_eq!(status, StatusCode::PARTIAL_CONTENT, "{range}");
        assert_member_headers(&headers, "video/mp4", &member.digest, 4096);
        assert!(body == source[first..first + 4096], "{range}");
    }
    assert_eq!(members.hashes(), 1);
}

#[tokio::test]
async fn a_ranged_read_of_a_corrupted_member_answers_500_and_never_its_bytes() {
    let mut h = harness();
    let source = video(b"isom", 70_000);
    let member = record(&mut h, "video/mp4", &source);
    let (app, members) = app_with_clock(&h, HOUR);
    for _ in 0..2 {
        let (status, _, body) = send(&app, "GET", &member.url, &[("range", "bytes=0-99")]).await;
        assert_eq!(status, StatusCode::PARTIAL_CONTENT);
        assert_eq!(body, &source[..100]);
    }
    assert_eq!(members.hashes(), 1, "checked once, then trusted");

    // One byte changes in place, far from the range asked.
    let mut corrupt = source.clone();
    corrupt[60_000] ^= 1;
    std::fs::write(member_path(&h, &member), &corrupt).unwrap();
    for range in ["bytes=0-99", "bytes=59990-60009", "bytes=-10"] {
        let (status, headers, body) = send(&app, "GET", &member.url, &[("range", range)]).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{range}");
        assert!(headers.get("content-range").is_none(), "{range}");
        assert_ne!(headers["content-type"], "video/mp4", "{range}");
        let error: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(error["error"]["code"], "internal", "{range}");
    }
    assert_eq!(
        members.hashes(),
        4,
        "a member that changed is checked at each read"
    );
}

#[tokio::test]
async fn a_member_that_left_the_disk_is_not_found_though_it_was_checked() {
    let mut h = harness();
    let source = video(b"isom", 4096);
    let member = record(&mut h, "video/mp4", &source);
    let (app, members) = app_with_clock(&h, HOUR);
    assert_eq!(send(&app, "GET", &member.url, &[]).await.0, StatusCode::OK);
    assert_eq!(members.hashes(), 1);

    std::fs::remove_file(member_path(&h, &member)).unwrap();
    for headers in [vec![], vec![("range", "bytes=0-1")]] {
        let (status, ..) = send(&app, "GET", &member.url, &headers).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{headers:?}");
    }
    assert_eq!(members.hashes(), 1);
}

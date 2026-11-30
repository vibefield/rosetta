//! The image cache's close: what a store's delete waits for, and what it
//! leaves unanswered.

use super::*;
use axum::http::StatusCode;
use futures_util::FutureExt;
use http_body_util::BodyExt;

/// A store's cache in `dir`, a picture its media folder holds (by its member
/// name) and a picture outside the store, as a tool read one.
fn store(dir: &Path) -> (Arc<ImageCache>, String, PathBuf) {
    let db = dir.join("stores").join("alpha").join("store.db");
    let cache = Arc::new(ImageCache::new(&db));
    let mut png = Vec::new();
    image::RgbImage::from_fn(48, 32, |x, y| image::Rgb([x as u8, y as u8, 7]))
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .unwrap();
    let member = format!("{}.png", blake3::hash(&png).to_hex());
    fs::create_dir_all(&cache.root).unwrap();
    fs::write(cache.root.join(&member), &png).unwrap();
    let read = dir.join("work").join("shot.png");
    fs::create_dir_all(read.parent().unwrap()).unwrap();
    fs::write(&read, &png).unwrap();
    (cache, member, read)
}

/// The rendition `answer` gives.
fn given(answer: Result<Response, Failure>) -> Response {
    match answer {
        Ok(response) => response,
        Err(failure) => panic!("no rendition: {}", failure.0),
    }
}

/// The close of `cache` waits while the bytes of `answer` are held, as a
/// connection holds them until it has written them, and ends once they are
/// dropped.
fn under_way_until_written(cache: &ImageCache, answer: Result<Response, Failure>) {
    let answer = given(answer);
    assert_eq!(answer.status(), StatusCode::OK);
    let mut body = answer.into_body();
    let bytes = body
        .frame()
        .now_or_never()
        .expect("a rendition's body is ready whole")
        .expect("a rendition has a body")
        .unwrap()
        .into_data()
        .unwrap();
    drop(body);
    assert!(!bytes.is_empty());
    assert!(
        !cache.close(Duration::from_millis(50)),
        "the close ended while the answer was still to be written"
    );
    drop(bytes);
    assert!(
        cache.close(Duration::ZERO),
        "the close still waits after the answer was written"
    );
}

/// A rendition is under way until its answer has been written, whichever way
/// it was made: from the store's own picture, from its cached file, or from a
/// file a tool read.
#[test]
fn a_rendition_is_under_way_until_its_answer_is_written() {
    let dir = tempfile::tempdir().unwrap();
    let (cache, member, _) = store(dir.path());
    under_way_until_written(&cache, cache.asset(&member, ImageVariant::Tile, false));

    let dir = tempfile::tempdir().unwrap();
    let (cache, member, _) = store(dir.path());
    drop(given(cache.asset(&member, ImageVariant::Tile, false)));
    let cached = cache.cached_asset(&member, ImageVariant::Tile);
    under_way_until_written(&cache, Ok(cached.expect("the rendition was cached")));

    let dir = tempfile::tempdir().unwrap();
    let (cache, _, read) = store(dir.path());
    under_way_until_written(&cache, cache.file(&read, ImageVariant::Full, false));
}

/// An answer dropped unsent (a 304 replaces it, its connection is gone) ends
/// its work at once.
#[test]
fn an_answer_dropped_unsent_ends_its_work() {
    let dir = tempfile::tempdir().unwrap();
    let (cache, member, _) = store(dir.path());
    drop(given(cache.asset(&member, ImageVariant::Tile, false)));
    assert!(cache.close(Duration::ZERO));
}

/// `cache` with one rendition of `read` under way and not yet made: it waits
/// for the picture's own lock, which the caller holds.
fn under_way(
    cache: &Arc<ImageCache>,
    read: &Path,
) -> std::thread::JoinHandle<Result<Response, Failure>> {
    let (worker, picture) = (cache.clone(), read.to_owned());
    let made = std::thread::spawn(move || worker.file(&picture, ImageVariant::Full, true));
    let deadline = Instant::now() + Duration::from_secs(30);
    while cache.work.lock().unwrap().busy == 0 {
        assert!(Instant::now() < deadline, "the rendition never began");
        std::thread::sleep(Duration::from_millis(2));
    }
    made
}

fn status(answer: Result<Response, Failure>) -> StatusCode {
    match answer {
        Ok(response) => response.status(),
        Err(failure) => failure.0,
    }
}

/// A rendition still being made when the close has waited its time answers
/// 404 when it ends, never the picture.
#[test]
fn a_rendition_that_outlives_the_close_answers_not_found() {
    let dir = tempfile::tempdir().unwrap();
    let (cache, _, read) = store(dir.path());
    let lock = cache.lock(&read);
    let held = lock.lock().unwrap();
    let made = under_way(&cache, &read);
    assert!(
        !cache.close(Duration::from_millis(50)),
        "the close ended with a rendition under way"
    );
    drop(held);
    assert_eq!(status(made.join().unwrap()), StatusCode::NOT_FOUND);
}

/// A rendition of a file a tool read, still being made when the close has
/// waited its time and the store's folder has gone, answers 404 as well: its
/// cache write fails there, and that is no fault of the daemon's.
#[test]
fn a_live_file_rendition_that_ends_after_its_folder_went_answers_not_found() {
    let dir = tempfile::tempdir().unwrap();
    let (cache, _, read) = store(dir.path());
    let lock = cache.lock(&read);
    let held = lock.lock().unwrap();
    let made = under_way(&cache, &read);
    assert!(!cache.close(Duration::from_millis(50)));
    let stores = dir.path().join("stores");
    fs::rename(stores.join("alpha"), stores.join(".deleting-alpha-1")).unwrap();
    drop(held);
    assert_eq!(status(made.join().unwrap()), StatusCode::NOT_FOUND);
}

/// A rendition that ends while the close waits answers 404 too, and the
/// close ends with it.
#[test]
fn a_rendition_that_ends_while_the_close_waits_answers_not_found() {
    let dir = tempfile::tempdir().unwrap();
    let (cache, _, read) = store(dir.path());
    let lock = cache.lock(&read);
    let held = lock.lock().unwrap();
    let made = under_way(&cache, &read);
    let closing = {
        let cache = cache.clone();
        std::thread::spawn(move || cache.close(Duration::from_secs(30)))
    };
    let deadline = Instant::now() + Duration::from_secs(30);
    while !cache.work.lock().unwrap().closed {
        assert!(Instant::now() < deadline, "the close never began");
        std::thread::sleep(Duration::from_millis(2));
    }
    drop(held);
    assert_eq!(status(made.join().unwrap()), StatusCode::NOT_FOUND);
    assert!(
        closing.join().unwrap(),
        "the close did not end with its work"
    );
}

/// The same on a real connection: a rendition is under way until its
/// connection has written its answer. The answer here is larger than a
/// loopback connection buffers, so it cannot be written whole while its
/// reader reads no more than its first bytes, and the close waits; once the
/// reader has read all of it, the close ends.
#[tokio::test(flavor = "multi_thread")]
async fn a_rendition_is_under_way_until_its_connection_has_written_its_answer() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let dir = tempfile::tempdir().unwrap();
    let (cache, _, _) = store(dir.path());
    let answering = cache.clone();
    let app = axum::Router::new().route(
        "/",
        axum::routing::get(move || {
            let cache = answering.clone();
            async move {
                let busy = cache.enter().expect("the cache is open");
                busy.answer(vec![7; 32 << 20], true)
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut reader = tokio::net::TcpStream::connect(address).await.unwrap();
    reader
        .write_all(b"GET / HTTP/1.1\r\nHost: rosetta\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut head = [0; 12];
    reader.read_exact(&mut head).await.unwrap();
    assert_eq!(&head, b"HTTP/1.1 200");

    let closing = cache.clone();
    let closed = tokio::task::spawn_blocking(move || closing.close(Duration::from_millis(300)));
    assert!(
        !closed.await.unwrap(),
        "the close ended while the connection still had the answer to write"
    );
    let mut rest = Vec::new();
    reader.read_to_end(&mut rest).await.unwrap();
    assert!(rest.len() > 32 << 20);
    let closed = tokio::task::spawn_blocking(move || cache.close(Duration::from_secs(30)));
    assert!(
        closed.await.unwrap(),
        "the close still waits after the connection wrote the answer"
    );
}

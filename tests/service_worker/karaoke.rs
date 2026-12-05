//! On-demand karaoke model download, SHA-256 verification, caching, cancellation,
//! and per-device preference isolation.

use axum::{
    Router, body::Body, extract::State, http::StatusCode, response::IntoResponse, routing::get,
};
use sha2::{Digest, Sha256};
use sonora::{
    karaoke::{KaraokeModelSpec, ensure_model, model_cache_path},
    model::Preferences,
    sync::SharedPreferences,
};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tempfile::tempdir;
use tokio::net::TcpListener;

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[derive(Clone)]
struct ModelServer {
    bytes: Arc<Vec<u8>>,
    hits: Arc<AtomicUsize>,
    status: StatusCode,
    slow_chunks: bool,
}

async fn serve_model(State(state): State<ModelServer>) -> impl IntoResponse {
    state.hits.fetch_add(1, Ordering::SeqCst);
    if state.status != StatusCode::OK {
        return (state.status, Body::empty()).into_response();
    }
    if !state.slow_chunks {
        return (StatusCode::OK, (*state.bytes).clone()).into_response();
    }
    let bytes = state.bytes;
    let stream = async_stream_chunks(bytes);
    (StatusCode::OK, Body::from_stream(stream)).into_response()
}

fn async_stream_chunks(
    bytes: Arc<Vec<u8>>,
) -> impl futures_util::Stream<Item = Result<Vec<u8>, std::io::Error>> {
    futures_util::stream::unfold((bytes, 0usize), |(bytes, offset)| async move {
        if offset >= bytes.len() {
            return None;
        }
        let end = (offset + 4096).min(bytes.len());
        let chunk = bytes[offset..end].to_vec();
        tokio::time::sleep(Duration::from_millis(25)).await;
        Some((Ok(chunk), (bytes, end)))
    })
}

async fn start_server(state: ModelServer) -> String {
    let app = Router::new()
        .route("/model.onnx", get(serve_model))
        .with_state(state);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}/model.onnx")
}

#[tokio::test]
async fn karaoke_model_downloads_verifies_checksum_and_reuses_cache() {
    let payload = vec![0x5au8; 64 * 1024];
    let hits = Arc::new(AtomicUsize::new(0));
    let url = start_server(ModelServer {
        bytes: Arc::new(payload.clone()),
        hits: hits.clone(),
        status: StatusCode::OK,
        slow_chunks: false,
    })
    .await;

    let dir = tempdir().unwrap();
    let spec = KaraokeModelSpec {
        filename: "test_vocals.onnx".into(),
        url,
        sha256: sha256_hex(&payload),
        size_bytes: Some(payload.len() as u64),
    };
    let client = reqwest::Client::new();
    let progress_calls = Arc::new(AtomicUsize::new(0));
    let pc = progress_calls.clone();
    let path = ensure_model(
        &client,
        dir.path(),
        &spec,
        Arc::new(AtomicBool::new(false)),
        move |_, _| {
            pc.fetch_add(1, Ordering::SeqCst);
        },
    )
    .await
    .unwrap();

    assert_eq!(path, model_cache_path(dir.path(), &spec));
    assert_eq!(std::fs::read(&path).unwrap(), payload);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert!(progress_calls.load(Ordering::SeqCst) >= 1);

    // No leftover temp files in cache dir.
    let entries: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
    assert_eq!(entries.len(), 1);

    // Second call hits cache without touching the server.
    let path2 = ensure_model(
        &client,
        dir.path(),
        &spec,
        Arc::new(AtomicBool::new(false)),
        |_, _| {},
    )
    .await
    .unwrap();
    assert_eq!(path2, path);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn karaoke_model_rejects_bad_checksum_without_leaving_partial_files() {
    let payload = vec![0xabu8; 16 * 1024];
    let hits = Arc::new(AtomicUsize::new(0));
    let url = start_server(ModelServer {
        bytes: Arc::new(payload.clone()),
        hits,
        status: StatusCode::OK,
        slow_chunks: false,
    })
    .await;

    let dir = tempdir().unwrap();
    let spec = KaraokeModelSpec {
        filename: "bad_checksum.onnx".into(),
        url,
        sha256: "0".repeat(64),
        size_bytes: Some(payload.len() as u64),
    };
    let client = reqwest::Client::new();
    let err = ensure_model(
        &client,
        dir.path(),
        &spec,
        Arc::new(AtomicBool::new(false)),
        |_, _| {},
    )
    .await
    .unwrap_err();
    assert!(
        err.to_string().to_lowercase().contains("checksum"),
        "expected checksum error, got: {err:#}"
    );
    assert!(!model_cache_path(dir.path(), &spec).exists());
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[tokio::test]
async fn karaoke_model_download_cancellation_cleans_up_temp_file() {
    let payload = vec![0x33u8; 64 * 1024];
    let hits = Arc::new(AtomicUsize::new(0));
    let url = start_server(ModelServer {
        bytes: Arc::new(payload.clone()),
        hits,
        status: StatusCode::OK,
        slow_chunks: true,
    })
    .await;

    let dir = tempdir().unwrap();
    let spec = KaraokeModelSpec {
        filename: "cancelled.onnx".into(),
        url,
        sha256: sha256_hex(&payload),
        size_bytes: Some(payload.len() as u64),
    };
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_trigger = cancel.clone();
    let client = reqwest::Client::new();
    let err = ensure_model(&client, dir.path(), &spec, cancel, move |downloaded, _| {
        if downloaded > 0 {
            cancel_trigger.store(true, Ordering::Release);
        }
    })
    .await
    .unwrap_err();
    assert!(
        err.to_string().to_lowercase().contains("cancel"),
        "expected cancellation error, got: {err:#}"
    );
    assert!(!model_cache_path(dir.path(), &spec).exists());
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[tokio::test]
async fn karaoke_model_download_http_error_cleans_up_temp_file() {
    let hits = Arc::new(AtomicUsize::new(0));
    let url = start_server(ModelServer {
        bytes: Arc::new(Vec::new()),
        hits,
        status: StatusCode::INTERNAL_SERVER_ERROR,
        slow_chunks: false,
    })
    .await;

    let dir = tempdir().unwrap();
    let spec = KaraokeModelSpec {
        filename: "error.onnx".into(),
        url,
        sha256: "0".repeat(64),
        size_bytes: None,
    };
    let client = reqwest::Client::new();
    let result = ensure_model(
        &client,
        dir.path(),
        &spec,
        Arc::new(AtomicBool::new(false)),
        |_, _| {},
    )
    .await;
    assert!(result.is_err());
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[test]
fn karaoke_preferences_are_per_device_and_excluded_from_sync() {
    let mut prefs = Preferences::default();
    assert!(!prefs.karaoke);
    assert_eq!(prefs.karaoke_vocal_gain, 0.0);

    prefs.karaoke = true;
    prefs.karaoke_vocal_gain = 0.35;
    let shared = SharedPreferences::from_preferences(&prefs);
    let default_shared = SharedPreferences::from_preferences(&Preferences::default());
    assert_eq!(
        shared, default_shared,
        "karaoke preferences must not appear in synced SharedPreferences"
    );

    // Applying shared preferences from another device must not clobber local karaoke settings.
    let remote = SharedPreferences::from_preferences(&Preferences::default());
    remote.apply(&mut prefs).unwrap();
    assert!(prefs.karaoke);
    assert!((prefs.karaoke_vocal_gain - 0.35).abs() < 1e-6);
}

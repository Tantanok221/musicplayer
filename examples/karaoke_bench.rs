//! Standalone real-time factor benchmark for HTDemucs vocal separation.
//!
//! Not run in CI or tests. Run manually on target hardware (e.g. Apple Silicon Mac):
//!   cargo run --release --example karaoke_bench
//! or with a pre-downloaded model file:
//!   cargo run --release --example karaoke_bench -- --model /path/to/htdemucs_ft_vocals.onnx

use anyhow::Result;
use sonora::karaoke::{
    DEFAULT_SEGMENT_LEN, MODEL_SAMPLE_RATE, OrtVocalSeparator, VocalSeparator, ensure_model,
    pinned_model,
};
use std::{
    path::PathBuf,
    sync::{Arc, atomic::AtomicBool},
    time::Instant,
};

#[tokio::main]
async fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let mut model_path: Option<PathBuf> = None;
    while let Some(arg) = args.next() {
        if arg == "--model" {
            model_path = args.next().map(PathBuf::from);
        }
    }

    let path = match model_path {
        Some(path) => path,
        None => {
            let paths = sonora::platform::Paths::new()?;
            let models_dir = paths.cache.join("models");
            let spec = pinned_model();
            eprintln!("Ensuring karaoke model in {} ...", models_dir.display());
            let client = reqwest::Client::new();
            ensure_model(
                &client,
                &models_dir,
                &spec,
                Arc::new(AtomicBool::new(false)),
                |downloaded, total| {
                    if let Some(total) = total {
                        let pct = (downloaded as f64 / total as f64) * 100.0;
                        eprint!("\rDownloading model: {pct:.1}% ({downloaded}/{total} bytes)");
                    }
                },
            )
            .await?
        }
    };
    eprintln!("\nLoading ONNX session from {} ...", path.display());
    let load_start = Instant::now();
    let mut separator = OrtVocalSeparator::load(&path)?;
    eprintln!(
        "Session loaded in {:.2}s",
        load_start.elapsed().as_secs_f64()
    );

    let seg = separator.segment_len();
    assert_eq!(seg, DEFAULT_SEGMENT_LEN);
    let window_seconds = seg as f64 / f64::from(MODEL_SAMPLE_RATE);

    let mut stereo = Vec::with_capacity(seg * 2);
    for i in 0..seg {
        let t = i as f64 / f64::from(MODEL_SAMPLE_RATE);
        stereo.push((std::f64::consts::TAU * 440.0 * t).sin() as f32 * 0.5);
        stereo.push((std::f64::consts::TAU * 660.0 * t).sin() as f32 * 0.5);
    }

    let windows = 3usize;
    let mut total_inference = 0.0f64;
    for w in 0..windows {
        let start = Instant::now();
        let vocals = separator.vocals(&stereo)?;
        let elapsed = start.elapsed().as_secs_f64();
        total_inference += elapsed;
        let rtf = window_seconds / elapsed;
        println!(
            "Window {}/{}: {:.2}s audio in {:.3}s (RTF = {:.2}x, {} output samples)",
            w + 1,
            windows,
            window_seconds,
            elapsed,
            rtf,
            vocals.len()
        );
    }

    let total_audio = window_seconds * windows as f64;
    let overall_rtf = total_audio / total_inference;
    println!(
        "Overall: {:.2}s audio in {:.3}s -> real-time factor = {:.2}x (needs > 1.33x for 25% overlap)",
        total_audio, total_inference, overall_rtf
    );
    Ok(())
}

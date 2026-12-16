//! `fastfind-gui`: the desktop window.
// No console window in release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod backend;
mod bench;
mod fonts;
mod highlight;
mod i18n;
mod icon_art;
mod icons;
mod meta;
mod settings;
mod theme;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use anyhow::{anyhow, Result};
use clap::Parser;
use eframe::egui;

#[derive(Parser)]
#[command(
    name = "fastfind-gui",
    version,
    about = "Find files by name, instantly"
)]
struct Args {
    /// Debug logging, also written to %LOCALAPPDATA%\fastfind\fastfind-gui.log
    /// (RUST_LOG overrides the level).
    #[arg(short, long)]
    verbose: bool,
    /// Initial query.
    #[arg(long, default_value = "")]
    query: String,
    /// Search a generated index of N entries instead of the saved ones.
    #[arg(long, hide = true)]
    synthetic: Option<usize>,
    /// Type a fixed script, write UI frame timings to this file, then exit.
    #[arg(long, hide = true)]
    bench_typing: Option<PathBuf>,
    /// With --bench-typing: also save window captures next to the report.
    #[arg(long, hide = true)]
    bench_shots: bool,
    /// Close the window once startup (loading, catch-up, scans) is done.
    #[arg(long, hide = true)]
    exit_when_ready: bool,
    /// Window language for this run (e.g. de, zh-Hans), not saved.
    #[arg(long, hide = true, value_parser = parse_lang)]
    lang: Option<fastfind_ntfs::Lang>,
    /// Initial window size, e.g. 700x500.
    #[arg(long, hide = true, value_parser = parse_size)]
    window_size: Option<(f32, f32)>,
}

fn parse_lang(s: &str) -> Result<fastfind_ntfs::Lang, String> {
    fastfind_ntfs::Lang::from_code(s).ok_or_else(|| "unknown language code".to_string())
}

fn parse_size(s: &str) -> Result<(f32, f32), String> {
    let (w, h) = s.split_once('x').ok_or("expected WIDTHxHEIGHT")?;
    match (w.parse::<f32>(), h.parse::<f32>()) {
        (Ok(w), Ok(h)) if w >= 200.0 && h >= 150.0 => Ok((w, h)),
        _ => Err("expected WIDTHxHEIGHT, at least 200x150".into()),
    }
}

fn init_logging(verbose: bool) {
    use tracing_subscriber::EnvFilter;
    let default = if verbose { "debug" } else { "warn" };
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default));
    // No log file from an elevated window: its folder is writable by the
    // user's unelevated programs.
    let file = (verbose && !fastfind_ntfs::is_elevated())
        .then(|| fastfind_ntfs::local_app_data().ok())
        .flatten()
        .map(|d| d.join("fastfind"))
        .and_then(|d| {
            std::fs::create_dir_all(&d).ok()?;
            std::fs::File::create(d.join("fastfind-gui.log")).ok()
        });
    let builder = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false);
    match file {
        Some(f) => builder
            .with_ansi(false)
            .with_writer(std::sync::Mutex::new(f))
            .init(),
        None => builder.with_writer(std::io::stderr).init(),
    }
}

fn main() -> Result<()> {
    let started = Instant::now();
    let args = Args::parse();
    init_logging(args.verbose);
    let opts = app::Options {
        query: args.query,
        mode: match args.synthetic {
            Some(n) => backend::StartMode::Synthetic(n),
            None => backend::StartMode::Saved,
        },
        bench_typing: args.bench_typing,
        bench_shots: args.bench_shots,
        exit_when_ready: args.exit_when_ready,
        lang: args.lang,
        started,
    };
    let fallback = std::env::var_os(FALLBACK_ENV).is_some();
    let native = eframe::NativeOptions {
        wgpu_options: wgpu_options(fallback),
        viewport: egui::ViewportBuilder::default()
            .with_title("fastfind")
            .with_icon(theme::app_icon())
            .with_inner_size(args.window_size.map_or([1280.0, 760.0], |(w, h)| [w, h]))
            .with_min_inner_size([480.0, 240.0]),
        ..Default::default()
    };
    let r = eframe::run_native(
        "fastfind",
        native,
        Box::new(move |cc| {
            WINDOW_CREATED.store(true, Ordering::Release);
            Ok(Box::new(app::App::new(cc, opts)))
        }),
    );
    match r {
        Ok(()) => Ok(()),
        // The renderer could not start (no usable OpenGL driver, e.g. in a
        // remote session). winit allows one event loop per process, so try
        // Direct3D 12 in a fresh process.
        Err(e) if !fallback && !WINDOW_CREATED.load(Ordering::Acquire) => {
            tracing::warn!(error = %e, "OpenGL renderer failed; restarting with Direct3D 12");
            std::process::Command::new(std::env::current_exe()?)
                .args(std::env::args_os().skip(1))
                .env(FALLBACK_ENV, "1")
                .spawn()?;
            Ok(())
        }
        Err(e) => Err(anyhow!("window failed: {e}")),
    }
}

/// Set in the child started after the OpenGL renderer failed.
const FALLBACK_ENV: &str = "FASTFIND_GUI_D3D12";

static WINDOW_CREATED: AtomicBool = AtomicBool::new(false);

/// Renderer backend, unless `WGPU_BACKEND` says otherwise: OpenGL, or
/// Direct3D 12 when OpenGL failed to start.
///
/// Measured on the dev machine (Intel UHD 630, release build, real 1.68M
/// entry index): OpenGL starts the first frame in 125 ms with a 321 MiB
/// working set; Direct3D 12 in 690 ms with 534 MiB (its driver alone adds
/// about 250 MiB). wgpu's default order tries Vulkan first, and that
/// machine's outdated Intel Vulkan driver crashed the process (0xC0000374).
/// Direct3D 12 stays as the fallback because it also runs on the WARP
/// software renderer when there is no GPU driver.
fn wgpu_options(fallback: bool) -> eframe::WgpuConfiguration {
    let mut cfg = eframe::WgpuConfiguration::default();
    // An elevated window ignores WGPU_BACKEND: it could select a backend that
    // crashes here (Vulkan did) or loads other code.
    if std::env::var_os("WGPU_BACKEND").is_none() || fastfind_ntfs::is_elevated() {
        if let eframe::egui_wgpu::WgpuSetup::CreateNew(setup) = &mut cfg.wgpu_setup {
            setup.instance_descriptor.backends = if fallback {
                eframe::wgpu::Backends::DX12
            } else {
                eframe::wgpu::Backends::GL
            };
        }
    }
    cfg
}

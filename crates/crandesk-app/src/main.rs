//! CranDesk CLI & desktop entrypoint:
//!   crandesk                                       # GUI lobby + persistent tray icon
//!   crandesk --tray                                # Start hidden in persistent tray with sharing active
//!   crandesk --share                               # Open GUI window with sharing active
//!   crandesk --connect <ip[:port]>                 # Open GUI viewer connected to host
//!   crandesk --host [--synthetic] [--port 9970]    # Run headless host daemon
//!   crandesk --bench <ip[:port]> [--seconds 3] [--synthetic-input]  # Measure RTT/Enc/Wire/Dec/E2E

use crandesk_app::client;
use crandesk_core::{default_config_dir, load_or_create_identity, TrustStore};
use crandesk_host::server::{HostConfig, start_host};
use crandesk_proto::DEFAULT_PORT;
use crandesk_proto::message::{CodecMode, InputAction};
use parking_lot::Mutex;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let args: Vec<String> = std::env::args().skip(1).collect();

    let mut host_mode = false;
    let mut tray_mode = false;
    let mut share_on_start = false;
    let mut synthetic = false;
    let mut auto_trust = false;
    let mut port = DEFAULT_PORT;
    let mut fps = 240u32;
    let mut connect_ep: Option<String> = None;
    let mut bench_ep: Option<String> = None;
    let mut bench_secs = 3u64;
    let mut bench_synthetic_input = false;
    let mut bench_region: Option<(f32, f32, f32, f32)> = None;
    let mut codec = CodecMode::Auto;
    let mut host_name: Option<String> = None;
    let mut android_host_serial: Option<Option<String>> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--host" => host_mode = true,
            "--tray" => {
                tray_mode = true;
                share_on_start = true;
            }
            "--share" => share_on_start = true,
            "--synthetic" => synthetic = true,
            "--synthetic-input" => bench_synthetic_input = true,
            "--auto-trust" => auto_trust = true,
            "--port" => {
                i += 1;
                if let Some(v) = args.get(i).and_then(|s| s.parse().ok()) {
                    port = v;
                }
            }
            "--fps" => {
                i += 1;
                if let Some(v) = args.get(i).and_then(|s| s.parse().ok()) {
                    fps = v;
                }
            }
            "--name" => {
                i += 1;
                host_name = args.get(i).cloned();
            }
            "--android-host" => {
                let next = args
                    .get(i + 1)
                    .filter(|s| !s.starts_with("--"))
                    .cloned();
                if next.is_some() {
                    i += 1;
                }
                android_host_serial = Some(next);
            }
            "--connect" => {
                i += 1;
                connect_ep = args.get(i).cloned();
            }
            "--bench" => {
                i += 1;
                bench_ep = args.get(i).cloned();
            }
            "--seconds" => {
                i += 1;
                if let Some(v) = args.get(i).and_then(|s| s.parse().ok()) {
                    bench_secs = v;
                }
            }
            "--region" => {
                i += 1;
                if let Some(s) = args.get(i) {
                    let parts: Vec<f32> = s.split(',').filter_map(|p| p.parse().ok()).collect();
                    if parts.len() == 4 {
                        bench_region = Some((parts[0], parts[1], parts[2], parts[3]));
                    }
                }
            }
            "--codec" => {
                i += 1;
                codec = match args.get(i).map(String::as_str) {
                    Some("tiles") => CodecMode::Tiles,
                    Some("h264") => CodecMode::H264,
                    Some("hevc") => CodecMode::Hevc,
                    _ => CodecMode::Auto,
                };
            }
            _ => {}
        }
        i += 1;
    }

    if let Some(serial) = android_host_serial {
        run_android_adb_host(serial.as_deref(), port, host_name.as_deref(), auto_trust);
        return;
    }

    if host_mode {
        run_host(host_name, port, synthetic, auto_trust, fps, codec);
        return;
    }

    if let Some(ep) = bench_ep {
        run_bench(&ep, bench_secs, fps, codec, bench_region, bench_synthetic_input);
        return;
    }

    #[cfg(feature = "desktop")]
    {
        if !tray_mode
            && crandesk_app::desktop_shell::try_activate_existing_instance(connect_ep.as_deref())
        {
            return;
        }
        let start_visible = !tray_mode || connect_ep.is_some();
        crandesk_app::desktop_shell::run(connect_ep, start_visible, share_on_start, host_name);
    }
}

fn run_host(
    name: Option<String>,
    port: u16,
    synthetic: bool,
    auto_trust: bool,
    fps: u32,
    codec: CodecMode,
) {
    let dir = default_config_dir();
    let identity = load_or_create_identity(&dir).expect("load/create identity");
    let trust_store = Arc::new(Mutex::new(TrustStore::load(&dir)));
    let node_name = name.unwrap_or_else(crandesk_app::sys_info::local_hostname);
    let _host = start_host(HostConfig {
        name: node_name,
        port,
        identity,
        trust_store,
        auto_trust,
        synthetic,
        synthetic_width: 1920,
        synthetic_height: 1080,
        max_fps: fps,
        preferred_codec: codec,
        bitrate_bps: 60_000_000,
        allow_video: true,
    })
    .expect("start host");

    loop {
        std::thread::sleep(Duration::from_secs(60));
    }
}

fn run_bench(
    endpoint: &str,
    seconds: u64,
    fps: u32,
    codec: CodecMode,
    region: Option<(f32, f32, f32, f32)>,
    synthetic_input: bool,
) {
    let dir = default_config_dir();
    let identity = load_or_create_identity(&dir).expect("load/create identity");
    let shared = Arc::new(Mutex::new(client::ViewerShared::default()));
    let sess = client::ViewerSession::connect(
        endpoint,
        "crandesk-bench",
        &identity,
        codec,
        fps,
        60_000_000,
        shared.clone(),
    )
    .expect("connect to host");

    if let Some((x, y, w, h)) = region {
        sess.set_region(x, y, w, h);
    }

    // Drain decoded hardware VideoFrames during headless --bench so hardware decoders
    // complete every frame and report honest decode_ms & dropped counts.
    let drain_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let drain_stop_bg = drain_stop.clone();
    let drain_shared = shared.clone();
    let drain_decoded = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let drain_decoded_bg = drain_decoded.clone();
    let drain_thread = std::thread::Builder::new()
        .name("crandesk-bench-drain".into())
        .spawn(move || {
            while !drain_stop_bg.load(std::sync::atomic::Ordering::Acquire) {
                let q = drain_shared.lock().video_frames.clone();
                if let Some(frames) = q {
                    while frames.next_frame().is_some() {
                        drain_decoded_bg.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        })
        .ok();

    let start = Instant::now();
    let end = start + Duration::from_secs(seconds.max(1));
    let mut step = 0u32;
    while Instant::now() < end {
        if synthetic_input {
            let t = (step as f32 * 0.03) % 1.0;
            sess.send_input(InputAction::PointerMoveAbs {
                x: 0.1 + 0.8 * t,
                y: 0.5,
            });
            step += 1;
        }
        std::thread::sleep(Duration::from_millis(8));
    }
    drain_stop.store(true, std::sync::atomic::Ordering::Release);
    if let Some(t) = drain_thread {
        let _ = t.join();
    }
    let hw_decoded_frames = drain_decoded.load(std::sync::atomic::Ordering::Relaxed);
    let (out,) = {
        let sh = shared.lock();
        let s = sh.stats;
        let dec_stats = sh.video_frames.as_ref().map(|f| f.stats());
        (serde_json::json!({
            "host": sh.connected_name,
            "path": sh.active_path.map(|p| p.label()),
            "addr": sh.active_addr,
            "codec": codec.label(),
            "frame_size": sh.frame_size,
            "frame_gen": sh.frame_gen,
            "hw_decoded_frames": hw_decoded_frames,
            "rtt_ms": s.rtt_ms,
            "encode_ms": s.encode_ms,
            "wire_ms": s.wire_ms,
            "decode_ms": s.decode_ms,
            "hw_decode_mean_ms": dec_stats.map(|d| d.mean_decode.as_secs_f32() * 1000.0),
            "hw_decode_max_ms": dec_stats.map(|d| d.max_decode.as_secs_f32() * 1000.0),
            "pipeline_ms": s.pipeline_ms,
            "e2e_p50_ms": s.total_e2e_ms,
            "e2e_p95_ms": s.p95_e2e_ms,
            "e2e_p99_ms": s.p99_e2e_ms,
            "fps": s.fps,
            "mbps": s.mbps,
            "avg_frame_kb": s.avg_frame_kb,
            "idr_count": s.idr_count,
            "dropped_frames": s.dropped_frames,
            "samples": s.samples,
        }),)
    };
    println!("{out}");
    sess.disconnect();
}

/// Launches Variant 2 (`CranDeskShellMain` via `app_process`) on an ADB-connected Android device,
/// pre-trusting this machine's Ed25519 identity so it immediately appears and accepts connections
/// in the CranDesk lobby with zero on-device consent dialogs.
fn run_android_adb_host(
    serial: Option<&str>,
    port: u16,
    custom_name: Option<&str>,
    auto_trust: bool,
) {
    use std::process::Command;
    let dir = default_config_dir();
    let id = load_or_create_identity(&dir).expect("load or create identity");
    let pub_hex = crandesk_proto::identity::to_hex(&id.public_key());

    let mut adb_prefix: Vec<String> = Vec::new();
    if let Some(s) = serial {
        adb_prefix.push("-s".into());
        adb_prefix.push(s.into());
    }
    let path_out = Command::new("adb")
        .args(&adb_prefix)
        .args(["shell", "pm", "path", "dev.crandesk.app"])
        .output()
        .expect("run adb pm path");
    if !path_out.status.success() {
        eprintln!(
            "adb pm path failed: {}",
            String::from_utf8_lossy(&path_out.stderr)
        );
        std::process::exit(1);
    }
    let apk_line = String::from_utf8_lossy(&path_out.stdout);
    let Some(apk_path) = apk_line
        .lines()
        .find_map(|l| l.trim().strip_prefix("package:"))
        .filter(|s| !s.is_empty())
    else {
        eprintln!("dev.crandesk.app is not installed on target Android device");
        std::process::exit(1);
    };

    let mut remote_cmd = format!(
        "CLASSPATH='{apk_path}' app_process /system/bin dev.crandesk.app.CranDeskShellMain --apk '{apk_path}' --port {port} --trust-pubkey '{pub_hex}'"
    );
    if let Some(n) = custom_name {
        remote_cmd.push_str(&format!(" --name '{}'", n.replace('\'', "")));
    }
    if auto_trust {
        remote_cmd.push_str(" --auto-trust");
    }
    log::info!("Starting Android CranDeskShellMain (port {port}, apk={apk_path})...");
    let status = Command::new("adb")
        .args(&adb_prefix)
        .args(["shell", &remote_cmd])
        .status()
        .expect("launch adb shell host");
    if !status.success() {
        std::process::exit(status.code().unwrap_or(1));
    }
}

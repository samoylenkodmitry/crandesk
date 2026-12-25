//! CranDesk CLI & desktop entrypoint:
//!   crandesk                                       # GUI lobby + viewer
//!   crandesk --connect <ip[:port]>                 # Open GUI viewer connected to host
//!   crandesk --host [--synthetic] [--port 9970]    # Run headless host daemon
//!   crandesk --bench <ip[:port]> [--seconds 3]     # Measure real RTT/Enc/Wire/Dec/E2E p50/p95/p99

use crandesk_app::{AppController, CranDeskRoot, client};
use crandesk_core::{default_config_dir, load_or_create_identity, TrustStore};
use crandesk_host::server::{HostConfig, start_host};
use crandesk_proto::DEFAULT_PORT;
use crandesk_proto::message::{CodecMode, InputAction};
use parking_lot::Mutex;
use crandesk_ui::DeskHostHandle;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let args: Vec<String> = std::env::args().skip(1).collect();

    let mut host_mode = false;
    let mut synthetic = false;
    let mut auto_trust = false;
    let mut port = DEFAULT_PORT;
    let mut fps = 240u32;
    let mut connect_ep: Option<String> = None;
    let mut bench_ep: Option<String> = None;
    let mut bench_secs = 3u64;
    let mut codec = CodecMode::Auto;
    let mut host_name: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--host" => host_mode = true,
            "--synthetic" => synthetic = true,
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

    if host_mode {
        run_host(host_name, port, synthetic, auto_trust, fps, codec);
        return;
    }

    if let Some(ep) = bench_ep {
        run_bench(&ep, bench_secs, fps, codec);
        return;
    }

    #[cfg(feature = "desktop")]
    {
        let ctrl = DeskHostHandle(std::rc::Rc::new(AppController::new(connect_ep, false)));
        cranpose::AppLauncher::new()
            .with_title("CranDesk")
            .with_size(1280, 760)
            .run(move || {
                CranDeskRoot(ctrl.clone());
            });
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
        bitrate_bps: 40_000_000,
        allow_video: true,
    })
    .expect("start host");

    loop {
        std::thread::sleep(Duration::from_secs(60));
    }
}

fn run_bench(endpoint: &str, seconds: u64, fps: u32, codec: CodecMode) {
    let dir = default_config_dir();
    let identity = load_or_create_identity(&dir).expect("load/create identity");
    let shared = Arc::new(Mutex::new(client::ViewerShared::default()));
    let sess = client::ViewerSession::connect(
        endpoint,
        "crandesk-bench",
        &identity,
        codec,
        fps,
        40_000_000,
        shared.clone(),
    )
    .expect("connect to host");

    let start = Instant::now();
    let end = start + Duration::from_secs(seconds.max(1));
    let mut step = 0u32;
    while Instant::now() < end {
        let t = (step as f32 * 0.03) % 1.0;
        sess.send_input(InputAction::PointerMoveAbs {
            x: 0.1 + 0.8 * t,
            y: 0.5,
        });
        step += 1;
        std::thread::sleep(Duration::from_millis(8));
    }
    let (out, ) = {
        let sh = shared.lock();
        let s = sh.stats;
        (serde_json::json!({
            "host": sh.connected_name,
            "path": sh.active_path.map(|p| p.label()),
            "addr": sh.active_addr,
            "codec": codec.label(),
            "frame_size": sh.frame_size,
            "frame_gen": sh.frame_gen,
            "rtt_ms": s.rtt_ms,
            "encode_ms": s.encode_ms,
            "wire_ms": s.wire_ms,
            "decode_ms": s.decode_ms,
            "e2e_p50_ms": s.total_e2e_ms,
            "e2e_p95_ms": s.p95_e2e_ms,
            "e2e_p99_ms": s.p99_e2e_ms,
            "fps": s.fps,
            "mbps": s.mbps,
            "samples": s.samples,
        }),)
    };
    println!("{out}");
    sess.disconnect();
}

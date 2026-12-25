# CranDesk

Ultra-low-latency direct LAN and Tailscale remote desktop built on [Cranpose](https://github.com/samoylenkodmitry/Cranpose) and [CranVR](https://github.com/samoylenkodmitry/cranvr) cryptographic/streaming primitives, targeting **macOS, Linux, CranOS, iOS, and Android** with zero relay server required.

## Architecture

- **`crandesk-proto`**: Wire protocol (`CRDK` v1), amplification-bounded LAN discovery + local candidate enumeration (Thunderbolt, Ethernet LAN, Wi-Fi, Tailscale), mutual X25519 + Ed25519 + HKDF-SHA256 + AES-256-GCM session handshake reusing `cranvr-proto`, and fixed-offset hot-path UDP framing (`Probe`, `Input`, `CursorPos`, `TileHeader`, `VideoHeader`, `Feedback`).
- **`crandesk-core`**: `64×64` dirty-tile diffing & LZ4 block codec (exact lossless RGB, sub-millisecond small edits, native CranOS compatibility), multi-path RTT scorer with hysteresis (prefers Thunderbolt → Ethernet LAN → Wi-Fi → direct Tailscale), adaptive tile/video controller, rolling `p50`/`p95`/`p99` latency histogram, and persisted Ed25519 identity/trust store.
- **`crandesk-host`**: Native host capture, cursor tracking, input injection, and hardware video encode:
  - **macOS**: ScreenCaptureKit + `CGEventPost` + `cranvr-vt` (VideoToolbox low-latency HEVC).
  - **Linux**: X11 `XShm` (heap-pinned `XShmSegmentInfo`) + `XDamage` incremental dirty rects + `XFixes` cursor bitmap/hotspot + `XTest` injection + hardware `h264_nvenc` / `h264_vaapi` (`-low_power 1`) via `ffmpeg`.
  - **Synthetic**: Deterministic 1080p@240Hz pattern with pointer-echo target for headless CI and cross-machine latency verification.
- **`crandesk-ui`**: Shared Cranpose UI (`LobbyScreen` + `ViewerScreen` + instant local cursor overlay + live latency HUD), compiling with `default-features = false` for CranOS embedding.
- **`crandesk-app`**: Multiplatform Cranpose app (`desktop`, `android`, `ios`) + headless `--host` daemon + `--bench` stage-by-stage latency probe.

## Usage

```bash
# Run host daemon on a machine (single TCP+UDP port 9970)
crandesk --host --fps 240 --codec auto --name my-box

# Open GUI viewer / lobby (scans LAN automatically; also accepts Tailscale IPs)
crandesk
crandesk --connect 192.168.1.5

# Measure real RTT, encode, wire, decode, and E2E p50/p95/p99 latency
crandesk --bench 192.168.1.5:9970 --seconds 3 --fps 200 --codec tiles
```

## Measured Latency (Release Builds, Encrypted End-to-End)

| Path | Resolution / Mode | FPS | Encode | Decode | RTT | E2E p50 | Notes |
|---|---|---:|---:|---:|---:|---:|---|
| Loopback (Mac M5) | 1920×1080 Tiles | 217 | 0.016 ms | 0.009 ms | 0.120 ms | **0.284 ms** | p95 4.69 ms, p99 5.00 ms (582 samples) |
| Loopback (Mac M5) | 1920×1080 HW HEVC (`cranvr-vt` + `VideoDecoder`) | 94 | 0.629 ms | 0.598 ms | 1.87 ms | **9.34 ms** | 0.57 Mbps (214 samples); best for full-screen motion |
| Mac M5 → Linux Intel UHD 730 (LAN) | 1920×1080 Tiles | 232 | 0.036 ms | 0.012 ms | 3.65 ms | **1.91 ms** | 3.36 Mbps (408 samples) |
| Mac M5 → Linux Intel UHD 730 (via Tailscale IP) | 1920×1080 Tiles | — | 0.011 ms | 0.013 ms | 4.43 ms | **2.25 ms** | Auto-upgraded from TS IP to direct LAN |
| Mac M5 → Linux RTX 2070 (Tailscale direct) | 1920×1080 Tiles | ~177 | 0.020 ms | 0.012 ms | 4.28 ms | **2.17 ms** | 466 samples |
| Mac M5 ↔ Mac M3 Pro (Wi-Fi LAN) | 1920×1080 Tiles | ~203 | 0.016 ms | 0.056 ms | 18.75 ms | **9.44 ms** | Dominated by Wi-Fi power-save RTT (72 µs compute) |
| Mac M5 → Linux Intel UHD 730 (live `DISPLAY=:0` XShm) | 1920×1080 Tiles | idle | 3.57 ms (KF) | 0.012 ms | 2.96 ms | 15.2 ms (KF) | Zero frames sent when XDamage is idle |

> True `<5 ms` glass-to-pixel latency requires **wired Ethernet or Thunderbolt** (<0.4 ms RTT) and a **200–240 Hz display** (5.0–4.2 ms/frame). On 60 Hz panels, display scanout alone adds 8.3 ms avg (16.7 ms worst).

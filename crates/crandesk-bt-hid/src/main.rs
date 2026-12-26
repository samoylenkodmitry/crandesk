//! `crandesk-bt-hid` daemon: bridges CranDesk LAN input packets (`CRHD` UDP `:9971`) into
//! low-latency Bluetooth HID Mouse + Keyboard reports for stock iOS (AssistiveTouch) or serial
//! BLE HID dongles (e.g. ESP32-S3 attached to bare-metal CranOS).

use crandesk_bt_hid::{
    HID_BRIDGE_PORT, HID_MAGIC, HidReport, HidTranslator, KIND_HID_ANSWER, KIND_HID_QUERY,
    decode_hid_input,
};
use std::io::Write;
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::process::{ChildStdin, Command, Stdio};

enum OutputSink {
    LogOnly,
    Pipe(ChildStdin),
    Serial(std::fs::File),
}

impl OutputSink {
    fn send_report(&mut self, report: &HidReport) {
        let frame = report.to_bt_interrupt_frame();
        match self {
            OutputSink::LogOnly => log::debug!("HID report: {:02x?}", frame),
            OutputSink::Pipe(stdin) => {
                let mut packet = Vec::with_capacity(2 + frame.len());
                packet.push(frame.len() as u8);
                packet.extend_from_slice(&frame);
                if let Err(e) = stdin.write_all(&packet).and_then(|()| stdin.flush()) {
                    log::warn!("BT HID pipe write failed: {e}");
                }
            }
            OutputSink::Serial(file) => {
                // Framed `[0xAA, 0x55, len, ...frame]` for ESP32-S3 / nRF52840 USB-serial BLE HID.
                let mut packet = Vec::with_capacity(3 + frame.len());
                packet.extend_from_slice(&[0xAA, 0x55, frame.len() as u8]);
                packet.extend_from_slice(&frame);
                let _ = file.write_all(&packet);
            }
        }
    }
}

fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut port = HID_BRIDGE_PORT;
    let mut bluez_helper: Option<String> = None;
    let mut serial_dev: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                println!(
                    "crandesk-bt-hid — Bluetooth HID mouse/keyboard bridge for stock iOS\n\n\
                     Usage: crandesk-bt-hid [--port <PORT>] [--bluez-helper <SCRIPT> | --serial <DEV>]"
                );
                return;
            }
            "--port" => {
                i += 1;
                if let Some(p) = args.get(i).and_then(|s| s.parse().ok()) {
                    port = p;
                }
            }
            "--bluez-helper" => {
                i += 1;
                bluez_helper = args.get(i).cloned();
            }
            "--serial" => {
                i += 1;
                serial_dev = args.get(i).cloned();
            }
            _ => {}
        }
        i += 1;
    }

    let mut _child = None;
    let mut sink = if let Some(dev) = serial_dev {
        let f = std::fs::OpenOptions::new()
            .write(true)
            .open(&dev)
            .unwrap_or_else(|e| panic!("open serial HID bridge {dev}: {e}"));
        log::info!("crandesk-bt-hid streaming to USB-serial BLE HID bridge {dev}");
        OutputSink::Serial(f)
    } else if let Some(helper) = bluez_helper {
        let mut child = Command::new("python3")
            .arg(&helper)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap_or_else(|e| panic!("spawn BlueZ HID helper {helper}: {e}"));
        let stdin = child.stdin.take().expect("helper stdin");
        _child = Some(child);
        log::info!("crandesk-bt-hid streaming to BlueZ HID helper {helper}");
        OutputSink::Pipe(stdin)
    } else {
        log::info!("crandesk-bt-hid running in dry-run log mode (pass --bluez-helper or --serial)");
        OutputSink::LogOnly
    };

    let sock = socket2::Socket::new(
        socket2::Domain::IPV4,
        socket2::Type::DGRAM,
        Some(socket2::Protocol::UDP),
    )
    .expect("create UDP socket");
    let _ = sock.set_reuse_address(true);
    let _ = sock.set_broadcast(true);
    sock.bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, port).into())
        .expect("bind HID UDP port");
    let udp: UdpSocket = sock.into();
    log::info!("crandesk-bt-hid listening on 0.0.0.0:{port}");

    let mut translator = HidTranslator::default();
    let mut buf = [0u8; 1024];
    loop {
        let Ok((n, src)) = udp.recv_from(&mut buf) else {
            continue;
        };
        if n < 5 || buf[0..4] != HID_MAGIC {
            continue;
        }
        match buf[4] {
            KIND_HID_QUERY => {
                let mut reply = Vec::with_capacity(32);
                reply.extend_from_slice(&HID_MAGIC);
                reply.push(KIND_HID_ANSWER);
                reply.extend_from_slice(b"CranDesk-BT-HID");
                let _ = udp.send_to(&reply, src);
            }
            _ => {
                if let Some(action) = decode_hid_input(&buf[..n]) {
                    for report in translator.translate(&action) {
                        sink.send_report(&report);
                    }
                }
            }
        }
    }
}

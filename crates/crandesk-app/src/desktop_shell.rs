//! Persistent desktop system tray, closeable main window, single-instance activation,
//! and native window/tray icon loading for macOS, Linux, and Windows.

use crate::{AppController, CranDeskRoot};
#[cfg(target_os = "macos")]
use cranpose::{KeyShortcut, Menu, MenuBar};
use cranpose::{
    AppLauncher, ApplicationPresence, CheckItem, DesktopIntegration, DesktopIntegrationContext,
    DesktopWaker, DesktopWindow, MenuEntry, MenuItem, Tray, TraySpec, WindowConfig, WindowFocus,
    WindowModifierExt, WindowState, composable, prelude::*, rememberWindowState,
    set_application_presence,
};
use cranpose_core::{MutableState, SideEffect, mutableStateOf, remember};
#[cfg(target_os = "macos")]
use cranpose_ui::{Key, Modifiers};
use cranpose_ui::{BoxSpec, ImageBitmap, Modifier};
use crandesk_core::default_config_dir;
use crandesk_ui::{DeskHostHandle, DeskUiHost};
use parking_lot::Mutex;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

const WIN_ICON_RGBA: &[u8] = include_bytes!("../../../assets/crandesk-icon-64.rgba");
#[cfg(not(target_os = "macos"))]
const WIN_ICON_SHARING_RGBA: &[u8] =
    include_bytes!("../../../assets/crandesk-icon-sharing-64.rgba");
#[cfg(target_os = "macos")]
const TRAY_TEMPLATE_IDLE_RGBA: &[u8] = include_bytes!("../../../assets/tray-template-44.rgba");
#[cfg(target_os = "macos")]
const TRAY_TEMPLATE_SHARING_RGBA: &[u8] = include_bytes!("../../../assets/tray-sharing-44.rgba");

/// Returns the embedded 64×64 CranDesk icon for desktop window titlebars/taskbars.
pub fn window_icon() -> ImageBitmap {
    ImageBitmap::from_rgba8(64, 64, WIN_ICON_RGBA.to_vec()).expect("valid 64x64 window icon")
}

/// Returns `(icon, templated)` for the persistent system tray icon.
fn tray_icon(sharing: bool) -> (ImageBitmap, bool) {
    #[cfg(target_os = "macos")]
    {
        let raw = if sharing {
            TRAY_TEMPLATE_SHARING_RGBA
        } else {
            TRAY_TEMPLATE_IDLE_RGBA
        };
        let bmp =
            ImageBitmap::from_rgba8(44, 44, raw.to_vec()).expect("valid 44x44 tray template");
        (bmp, true)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let raw = if sharing {
            WIN_ICON_SHARING_RGBA
        } else {
            WIN_ICON_RGBA
        };
        let bmp = ImageBitmap::from_rgba8(64, 64, raw.to_vec()).expect("valid 64x64 tray icon");
        (bmp, false)
    }
}

#[cfg(unix)]
fn control_socket_path() -> PathBuf {
    default_config_dir().join("ui.sock")
}

/// If another CranDesk GUI/tray instance is already running on this machine, asks it to show
/// (and optionally connect to `connect_ep`) and returns `true` so this duplicate launch exits.
pub fn try_activate_existing_instance(connect_ep: Option<&str>) -> bool {
    #[cfg(unix)]
    {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixStream;
        use std::time::Duration;

        let path = control_socket_path();
        let Ok(mut stream) = UnixStream::connect(&path) else {
            return false;
        };
        let _ = stream.set_read_timeout(Some(Duration::from_millis(600)));
        let _ = stream.set_write_timeout(Some(Duration::from_millis(600)));
        let cmd = match connect_ep {
            Some(ep) if !ep.is_empty() => format!("CONNECT:{ep}\n"),
            _ => "SHOW\n".to_owned(),
        };
        if stream.write_all(cmd.as_bytes()).is_err() {
            return false;
        }
        let mut reply = [0u8; 8];
        matches!(stream.read(&mut reply), Ok(n) if n >= 2 && &reply[..2] == b"OK")
    }
    #[cfg(not(unix))]
    {
        let _ = connect_ep;
        false
    }
}

struct BridgeState {
    show_requested: bool,
    pending_connect: Option<String>,
    waker: Option<DesktopWaker>,
    window_open_state: Option<MutableState<bool>>,
    tray_rev_state: Option<MutableState<u64>>,
}

struct DesktopBridge {
    inner: Mutex<BridgeState>,
    stop: AtomicBool,
    last_epoch: AtomicU64,
}

impl DesktopBridge {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(BridgeState {
                show_requested: false,
                pending_connect: None,
                waker: None,
                window_open_state: None,
                tray_rev_state: None,
            }),
            stop: AtomicBool::new(false),
            last_epoch: AtomicU64::new(0),
        })
    }

    fn request_show(&self, connect_ep: Option<String>) {
        let waker = {
            let mut st = self.inner.lock();
            st.show_requested = true;
            if let Some(ep) = connect_ep {
                st.pending_connect = Some(ep);
            }
            st.waker.clone()
        };
        if let Some(w) = waker {
            w.wake();
        }
    }

    fn wake(&self) {
        let waker = self.inner.lock().waker.clone();
        if let Some(w) = waker {
            w.wake();
        }
    }

    fn bind_states(&self, open: MutableState<bool>, rev: MutableState<u64>) {
        let mut st = self.inner.lock();
        st.window_open_state = Some(open);
        st.tray_rev_state = Some(rev);
    }

    fn shutdown(&self) {
        self.stop.store(true, Ordering::Release);
        #[cfg(unix)]
        {
            let _ = std::fs::remove_file(control_socket_path());
        }
    }
}

struct TrayBridgeIntegration {
    bridge: Arc<DesktopBridge>,
    ctrl: Arc<AppController>,
    #[cfg(target_os = "macos")]
    reopen_installed: bool,
}

impl TrayBridgeIntegration {
    fn new(bridge: Arc<DesktopBridge>, ctrl: Arc<AppController>) -> Self {
        Self {
            bridge,
            ctrl,
            #[cfg(target_os = "macos")]
            reopen_installed: false,
        }
    }
}

impl DesktopIntegration for TrayBridgeIntegration {
    fn window_opened(
        &mut self,
        _window: &DesktopWindow<'_>,
        context: &mut DesktopIntegrationContext<'_>,
    ) {
        self.bridge.inner.lock().waker = Some(context.waker());
        #[cfg(target_os = "macos")]
        if !self.reopen_installed {
            self.reopen_installed = true;
            macos_reopen::install(Arc::clone(&self.bridge));
        }
    }

    fn about_to_wait(&mut self, context: &mut DesktopIntegrationContext<'_>) {
        if self.bridge.inner.lock().waker.is_none() {
            self.bridge.inner.lock().waker = Some(context.waker());
        }

        // Avoid disk I/O (`refresh_disk_cache_if_stale`) on the UI main thread after every mouse
        // move; `crandesk-tray-watch` refreshes disk state every 300 ms in the background.
        let cur_epoch = self.ctrl.ui_epoch_fast();
        let epoch_changed = self.bridge.last_epoch.swap(cur_epoch, Ordering::AcqRel) != cur_epoch;
        let auto_open_for_approval = self.ctrl.has_pending_approvals_cached();

        let (show_now, connect_ep, open_state, rev_state) = {
            let mut st = self.bridge.inner.lock();
            let show = st.show_requested || auto_open_for_approval;
            st.show_requested = false;
            (
                show,
                st.pending_connect.take(),
                st.window_open_state,
                st.tray_rev_state,
            )
        };

        if let Some(ep) = connect_ep {
            self.ctrl.connect(ep);
        }

        if show_now && let Some(open) = open_state {
            if open.get_non_reactive() {
                bring_to_front();
            } else {
                let _ = context.update(move || {
                    open.set(true);
                });
            }
        }
        if (epoch_changed || show_now)
            && let Some(rev) = rev_state
        {
            let _ = context.update(move || {
                rev.set(rev.get_non_reactive().wrapping_add(1));
            });
        }
    }
}

#[cfg(unix)]
fn spawn_single_instance_listener(bridge: Arc<DesktopBridge>) {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;
    use std::time::Duration;

    let path = control_socket_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::remove_file(&path);
    let Ok(listener) = UnixListener::bind(&path) else {
        log::warn!("could not bind single-instance socket {}", path.display());
        return;
    };
    let _ = listener.set_nonblocking(true);

    let _ = std::thread::Builder::new()
        .name("crandesk-ui-ipc".into())
        .spawn(move || {
            while !bridge.stop.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                        let mut line = String::new();
                        if BufReader::new(&stream).read_line(&mut line).is_ok() {
                            let trimmed = line.trim();
                            if let Some(ep) = trimmed.strip_prefix("CONNECT:") {
                                bridge.request_show(Some(ep.to_owned()));
                            } else {
                                bridge.request_show(None);
                            }
                            let _ = stream.write_all(b"OK\n");
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(80));
                    }
                    Err(_) => break,
                }
            }
            let _ = std::fs::remove_file(&path);
        });
}

fn spawn_background_state_watcher(bridge: Arc<DesktopBridge>, ctrl: Arc<AppController>) {
    let _ = std::thread::Builder::new()
        .name("crandesk-tray-watch".into())
        .spawn(move || {
            let mut last = ctrl.ui_epoch();
            let mut had_pending = ctrl.has_pending_approvals();
            while !bridge.stop.load(Ordering::Acquire) {
                std::thread::sleep(std::time::Duration::from_millis(300));
                let cur = ctrl.ui_epoch();
                let pending = ctrl.has_pending_approvals();
                if pending && !had_pending {
                    bridge.request_show(None);
                } else if cur != last {
                    bridge.wake();
                }
                last = cur;
                had_pending = pending;
            }
        });
}

/// Runs the desktop CranDesk application with a persistent system tray icon, closeable main
/// window (closing hides to tray instead of quitting), and live sharing/autostart controls.
pub fn run(
    connect_ep: Option<String>,
    start_visible: bool,
    start_sharing: bool,
    custom_name: Option<String>,
) {
    #[cfg(target_os = "linux")]
    crate::autostart::install_linux_launcher_assets();

    let ctrl = Arc::new(AppController::new_with_name(
        connect_ep,
        start_sharing,
        custom_name,
    ));
    let bridge = DesktopBridge::new();

    #[cfg(unix)]
    spawn_single_instance_listener(Arc::clone(&bridge));
    spawn_background_state_watcher(Arc::clone(&bridge), Arc::clone(&ctrl));

    let root_ctrl = Arc::clone(&ctrl);
    let root_bridge = Arc::clone(&bridge);
    let host_handle = DeskHostHandle(Rc::new(ArcControllerAdapter(Arc::clone(&ctrl))));

    let launch_res = AppLauncher::new()
        .with_title("CranDesk")
        .with_application_id("dev.crandesk.app")
        .with_window_icon(window_icon())
        .with_presence(ApplicationPresence::Accessory)
        .with_desktop_integration(TrayBridgeIntegration::new(
            Arc::clone(&bridge),
            Arc::clone(&ctrl),
        ))
        .try_run(move || {
            let window_open = remember(|| mutableStateOf(start_visible)).with(|s| *s);
            let window_state = rememberWindowState(1280.0, 760.0);
            let tray_rev = remember(|| mutableStateOf(0u64)).with(|s| *s);
            let _tick = tray_rev.get();
            root_bridge.bind_states(window_open, tray_rev);

            let open_now = window_open.get();
            let sharing_now = root_ctrl.host_running();
            let autostart_now = root_ctrl.autostart_enabled();

            // Sync macOS Dock icon & menu bar presence with window visibility:
            // visible window -> Regular (Dock icon + Cmd+Tab + focused foreground),
            // closed to tray -> Accessory (menu bar tray icon only, 0 GPU overhead).
            // AppLauncher starts in Accessory mode, so initialize `prev_open` to `false`.
            let prev_open = remember(|| std::cell::Cell::new(false));
            let ctrl_presence = Arc::clone(&root_ctrl);
            SideEffect(move || {
                let was_open = prev_open.with(|c| c.replace(open_now));
                if was_open != open_now {
                    if open_now {
                        set_application_presence(ApplicationPresence::Regular);
                        bring_to_front();
                    } else {
                        ctrl_presence.on_disconnect();
                        set_application_presence(ApplicationPresence::Accessory);
                    }
                }
            });

            // Persistent system tray icon (stays alive even when main window is closed).
            let (icon, templated) = tray_icon(sharing_now);
            let tooltip = if sharing_now {
                "CranDesk — Sharing Active"
            } else {
                "CranDesk"
            };
            let show_window = move || {
                if window_open.get_non_reactive() {
                    bring_to_front();
                } else {
                    window_open.set(true);
                }
            };
            let toggle_window = move || {
                if window_open.get_non_reactive() {
                    window_open.set(false);
                } else {
                    window_open.set(true);
                }
            };
            let ctrl_share = Arc::clone(&root_ctrl);
            let on_share_change = move |_next: bool| {
                ctrl_share.toggle_host();
                tray_rev.set(tray_rev.get_non_reactive().wrapping_add(1));
            };
            let ctrl_auto = Arc::clone(&root_ctrl);
            let on_autostart_change = move |next: bool| {
                ctrl_auto.set_autostart(next);
                tray_rev.set(tray_rev.get_non_reactive().wrapping_add(1));
            };
            let ctrl_quit = Arc::clone(&root_ctrl);
            let bridge_quit = Arc::clone(&root_bridge);
            let on_quit = move || {
                bridge_quit.shutdown();
                ctrl_quit.on_disconnect();
                ctrl_quit.stop_host();
                cranpose_services::exit_app();
            };

            let mut entries = vec![
                MenuEntry::Item(MenuItem::new(
                    if open_now {
                        "Hide Window"
                    } else {
                        "Open CranDesk"
                    },
                    toggle_window,
                )),
                MenuEntry::Separator,
                MenuEntry::Check(CheckItem::new(
                    "Share This Computer",
                    sharing_now,
                    on_share_change,
                )),
            ];
            if crate::autostart::is_supported() {
                entries.push(MenuEntry::Check(CheckItem::new(
                    "Start at Login",
                    autostart_now,
                    on_autostart_change,
                )));
            }
            entries.push(MenuEntry::Separator);
            entries.push(MenuEntry::Item(MenuItem::new("Quit CranDesk", on_quit)));

            let mut tray_spec = TraySpec::new(icon, tooltip)
                .on_action(show_window)
                .menu(entries);
            if templated {
                tray_spec = tray_spec.templated();
            }
            Tray(tray_spec);

            // Native macOS Window menu so Cmd+W closes the main window cleanly to tray.
            if open_now {
                #[cfg(target_os = "macos")]
                MenuBar(vec![Menu::new("Window").item(
                    MenuItem::new("Close Window", move || {
                        window_open.set(false);
                    })
                    .shortcut(KeyShortcut::new(Key::W, Modifiers::COMMAND)),
                )]);

                MainWindow(window_state, window_open, host_handle.clone());
            }
        });

    if let Err(err) = launch_res {
        log::error!("CranDesk desktop shell exited with error: {err}");
    }
    bridge.shutdown();
    ctrl.stop_host();
}

/// Separate composable scope so `window_state` reads (size/position updates during drag or
/// resize) recompose only the main window instead of rebuilding the tray icon and menu bar.
#[composable]
fn MainWindow(
    window_state: WindowState,
    window_open: MutableState<bool>,
    host_handle: DeskHostHandle,
) {
    Box(
        Modifier::empty()
            .window(
                WindowConfig::new_for_state("CranDesk", window_state)
                    .with_resizable(true)
                    .with_min_size(640.0, 480.0)
                    .with_focus(WindowFocus::Always)
                    .on_close_requested(move || {
                        window_open.set(false);
                    }),
            )
            .fill_max_size(),
        BoxSpec::default(),
        move || {
            CranDeskRoot(host_handle.clone());
        },
    );
}

#[cfg(target_os = "macos")]
fn bring_to_front() {
    use objc2::msg_send;
    use objc2::runtime::{AnyClass, AnyObject, Bool};
    unsafe {
        if let Some(cls) = AnyClass::get(c"NSApplication") {
            let app: *mut AnyObject = msg_send![cls, sharedApplication];
            if !app.is_null() {
                let _: () = msg_send![app, activateIgnoringOtherApps: Bool::YES];
            }
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn bring_to_front() {}

/// Thin `Arc<AppController>` wrapper implementing [`DeskUiHost`] so `DesktopShell` can share
/// `AppController` cleanly with background IPC/tray watchers and Cranpose's `Rc<dyn DeskUiHost>`.
struct ArcControllerAdapter(Arc<AppController>);

impl DeskUiHost for ArcControllerAdapter {
    fn ui_epoch(&self) -> u64 {
        self.0.ui_epoch()
    }
    fn state(&self) -> crandesk_ui::DeskUiState {
        self.0.state()
    }
    fn current_frame(&self) -> Option<ImageBitmap> {
        self.0.current_frame()
    }
    fn cursor_overlay(&self) -> Option<(f32, f32, Option<ImageBitmap>)> {
        self.0.cursor_overlay()
    }
    fn video_frames(&self) -> Option<cranpose::DecodedFrames> {
        self.0.video_frames()
    }
    fn on_video_frame_presented(
        &self,
        metadata: u64,
        width: u32,
        height: u32,
    ) -> Option<(f32, f32, f32, f32)> {
        self.0.on_video_frame_presented(metadata, width, height)
    }
    fn on_refresh_peers(&self) {
        self.0.on_refresh_peers();
    }
    fn on_connect(&self, endpoint: String) {
        self.0.on_connect(endpoint);
    }
    fn on_connect_usb_android(&self, serial: String) {
        self.0.on_connect_usb_android(serial);
    }
    fn on_open_android_control_settings(&self) {
        self.0.on_open_android_control_settings();
    }
    fn on_toggle_android_bt_hid(&self) {
        self.0.on_toggle_android_bt_hid();
    }
    fn on_disconnect(&self) {
        self.0.on_disconnect();
    }
    fn on_toggle_host(&self) {
        self.0.on_toggle_host();
    }
    fn on_toggle_autostart(&self) {
        self.0.on_toggle_autostart();
    }
    fn on_set_codec(&self, codec: crandesk_proto::message::CodecMode) {
        self.0.on_set_codec(codec);
    }
    fn on_request_keyframe(&self) {
        self.0.on_request_keyframe();
    }
    fn on_set_region(&self, x: f32, y: f32, w: f32, h: f32) {
        self.0.on_set_region(x, y, w, h);
    }
    fn on_viewport_size(&self, width_px: u32, height_px: u32) {
        self.0.on_viewport_size(width_px, height_px);
    }
    fn on_take_clipboard(&self) {
        self.0.on_take_clipboard();
    }
    fn on_paste_clipboard(&self, text: String) {
        self.0.on_paste_clipboard(text);
    }
    fn take_received_clipboard(&self) -> Option<String> {
        self.0.take_received_clipboard()
    }
    fn on_input(&self, action: crandesk_proto::message::InputAction) {
        self.0.on_input(action);
    }
    fn on_approve_peer(&self, id: String, allow_control: bool) {
        self.0.on_approve_peer(id, allow_control);
    }
    fn on_deny_peer(&self, id: String) {
        self.0.on_deny_peer(id);
    }
    fn on_set_peer_control(&self, pubkey_hex: String, allow_control: bool) {
        self.0.on_set_peer_control(pubkey_hex, allow_control);
    }
    fn on_revoke_peer(&self, pubkey_hex: String) {
        self.0.on_revoke_peer(pubkey_hex);
    }
}

/// Installs a macOS `NSAppleEventManager` handler for `kAEReopenApplication` (`aevt`/`rapp`)
/// so launching CranDesk from Spotlight/Finder/Applications while minimized to the menu bar
/// immediately reopens the main window without touching Cranpose's `NSApplicationDelegate`.
#[cfg(target_os = "macos")]
mod macos_reopen {
    use super::DesktopBridge;
    use objc2::runtime::{AnyClass, AnyObject, ClassBuilder, Sel};
    use objc2::{msg_send, sel};
    use std::sync::{Arc, OnceLock};

    const K_CORE_EVENT_CLASS: u32 = u32::from_be_bytes(*b"aevt");
    const K_AE_REOPEN_APPLICATION: u32 = u32::from_be_bytes(*b"rapp");

    static BRIDGE: OnceLock<Arc<DesktopBridge>> = OnceLock::new();

    extern "C" fn handle_reopen(
        _this: *mut AnyObject,
        _cmd: Sel,
        _event: *mut AnyObject,
        _reply: *mut AnyObject,
    ) {
        if let Some(b) = BRIDGE.get() {
            b.request_show(None);
        }
    }

    pub(super) fn install(bridge: Arc<DesktopBridge>) {
        if BRIDGE.set(bridge).is_err() {
            return;
        }
        unsafe {
            let Some(nsobject) = AnyClass::get(c"NSObject") else {
                return;
            };
            let cls = if let Some(existing) = AnyClass::get(c"CranDeskReopenHandler") {
                existing
            } else {
                let Some(mut builder) = ClassBuilder::new(c"CranDeskReopenHandler", nsobject)
                else {
                    return;
                };
                builder.add_method(
                    sel!(handleReopenEvent:withReplyEvent:),
                    handle_reopen
                        as extern "C" fn(*mut AnyObject, Sel, *mut AnyObject, *mut AnyObject),
                );
                builder.register()
            };
            let handler: *mut AnyObject = msg_send![cls, new];
            if handler.is_null() {
                return;
            }
            let Some(mgr_cls) = AnyClass::get(c"NSAppleEventManager") else {
                return;
            };
            let mgr: *mut AnyObject = msg_send![mgr_cls, sharedAppleEventManager];
            if mgr.is_null() {
                return;
            }
            let _: () = msg_send![
                mgr,
                setEventHandler: handler,
                andSelector: sel!(handleReopenEvent:withReplyEvent:),
                forEventClass: K_CORE_EVENT_CLASS,
                andEventID: K_AE_REOPEN_APPLICATION
            ];
            // `handler` is intentionally retained for process lifetime (never released).
        }
    }
}

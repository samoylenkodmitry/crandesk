//! iOS entrypoint launched by winit-uikit (`CranposeSceneDelegate`).

#[cfg(target_os = "ios")]
fn main() {
    use crandesk_app::{AppController, CranDeskRoot};
    use crandesk_ui::DeskHostHandle;
    use std::rc::Rc;

    let initial_connect = std::env::var("CRANDESK_CONNECT").ok().filter(|s| !s.is_empty());
    let ctrl = DeskHostHandle(Rc::new(AppController::new(initial_connect, false)));
    if let Err(err) = cranpose::AppLauncher::new()
        .with_title("CranDesk")
        .try_run(move || {
            CranDeskRoot(ctrl.clone());
        })
    {
        eprintln!("CranDesk iOS launch failed: {err}");
        std::process::exit(1);
    }
}

#[cfg(not(target_os = "ios"))]
fn main() {}

//! iOS entrypoint launched by winit-uikit (`CranposeSceneDelegate`).

#[cfg(target_os = "ios")]
fn main() {
    use crandesk_app::{AppController, CranDeskRoot};
    use crandesk_ui::DeskHostHandle;
    use std::rc::Rc;

    let ctrl = DeskHostHandle(Rc::new(AppController::new(None, false)));
    if let Err(err) = cranpose::IosAppLauncher::new()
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

//! 1Password shows its SSH approval only when the app asking is in front at the
//! moment `ssh` asks it to sign. A request from a background app is held in its
//! menu bar and times out after 60 seconds, even if the app comes forward later.
//! So a connect waiting on the agent brings Pluk forward through Launch Services
//! before `ssh` runs, and shows a window too small and far off screen to see
//! until the connect ends, then gives focus back to the app that was in front.

use std::sync::Mutex;

use tauri::{AppHandle, Manager, WebviewUrl, WebviewWindowBuilder};

const WINDOW_LABEL: &str = "signin";
const OFF_SCREEN: f64 = -10_000.0;

/// Connects running at the same time share one window.
static HOLDERS: Mutex<usize> = Mutex::new(0);

/// The app in front when the first connect took focus, by process ID.
#[cfg(target_os = "macos")]
static PREVIOUS_APP: Mutex<Option<libc::pid_t>> = Mutex::new(None);

pub struct SignInWindow {
    app: AppHandle,
}

impl Drop for SignInWindow {
    fn drop(&mut self) {
        let last = {
            let mut holders = HOLDERS.lock().unwrap_or_else(|p| p.into_inner());
            *holders = holders.saturating_sub(1);
            *holders == 0
        };
        if last {
            let app = self.app.clone();
            let _ = self.app.run_on_main_thread(move || close(&app));
        }
    }
}

pub fn open(app: &AppHandle) -> SignInWindow {
    let first = {
        let mut holders = HOLDERS.lock().unwrap_or_else(|p| p.into_inner());
        *holders += 1;
        *holders == 1
    };
    #[cfg(target_os = "macos")]
    if first {
        *PREVIOUS_APP.lock().unwrap_or_else(|p| p.into_inner()) = front_app_other_than_pluk();
    }
    #[cfg(not(target_os = "macos"))]
    let _ = first;
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || show(&handle));
    #[cfg(target_os = "macos")]
    activate_through_launch_services();
    SignInWindow { app: app.clone() }
}

/// True while a connect holds Pluk in front. The reopen that
/// `activate_through_launch_services` causes then focuses this window, not the main one.
pub fn is_held() -> bool {
    *HOLDERS.lock().unwrap_or_else(|p| p.into_inner()) > 0
}

/// Focus the sign-in window in answer to a reopen. Returns false when no
/// connect holds Pluk in front, so the caller shows the main window as usual.
pub fn take_reopen(app: &AppHandle) -> bool {
    if !is_held() {
        return false;
    }
    show(app);
    true
}

/// macOS 14 and later may refuse a background app's own request to come
/// forward, which `set_focus` makes. Opening Pluk's bundle through Launch
/// Services, as `open` does, still brings it forward.
#[cfg(target_os = "macos")]
fn activate_through_launch_services() {
    let Some(bundle) = std::env::current_exe()
        .ok()
        .and_then(|exe| {
            exe.ancestors()
                .find(|dir| dir.extension().is_some_and(|ext| ext == "app"))
                .map(std::path::Path::to_path_buf)
        })
    else {
        return;
    };
    if let Err(reason) = std::process::Command::new("/usr/bin/open")
        .arg(&bundle)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        eprintln!("Pluk couldn't come forward for the sign-in: {reason}");
    }
}

#[cfg(target_os = "macos")]
fn front_app_other_than_pluk() -> Option<libc::pid_t> {
    let front = objc2_app_kit::NSWorkspace::sharedWorkspace().frontmostApplication()?;
    let pid = front.processIdentifier();
    (pid != std::process::id() as libc::pid_t).then_some(pid)
}

/// Pluk is in front here, so macOS lets it hand focus to another app.
#[cfg(target_os = "macos")]
fn activate_app(pid: libc::pid_t) -> bool {
    objc2_app_kit::NSRunningApplication::runningApplicationWithProcessIdentifier(pid)
        .is_some_and(|front| {
            front.activateWithOptions(objc2_app_kit::NSApplicationActivationOptions::empty())
        })
}

fn show(app: &AppHandle) {
    if let Some(window) = app.get_webview_window(WINDOW_LABEL) {
        let _ = window.show();
        let _ = window.set_focus();
        return;
    }
    let Ok(blank) = "about:blank".parse() else {
        return;
    };
    let _ = WebviewWindowBuilder::new(app, WINDOW_LABEL, WebviewUrl::External(blank))
        .title("Pluk")
        .inner_size(1.0, 1.0)
        .position(OFF_SCREEN, OFF_SCREEN)
        .decorations(false)
        .shadow(false)
        .resizable(false)
        .skip_taskbar(true)
        .visible_on_all_workspaces(true)
        .focused(true)
        .build();
}

/// Hide the window and give focus back to the app the user was in. Without
/// one, Pluk hides when it has nothing else open. The window is kept for the next connect, because
/// macOS does not free a destroyed one until Pluk quits.
fn close(app: &AppHandle) {
    if is_held() {
        return;
    }
    if let Some(window) = app.get_webview_window(WINDOW_LABEL) {
        let _ = window.hide();
    }
    #[cfg(target_os = "macos")]
    {
        let previous = PREVIOUS_APP.lock().unwrap_or_else(|p| p.into_inner()).take();
        if previous.is_some_and(activate_app) {
            return;
        }
        let main_visible = app
            .get_webview_window("main")
            .and_then(|w| w.is_visible().ok())
            .unwrap_or(false);
        if !main_visible && app.get_webview_window("confirm").is_none() {
            let _ = app.hide();
        }
    }
}

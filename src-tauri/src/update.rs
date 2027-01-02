//! Check for Updates… (tauri-plugin-updater). Runs only when the user picks the menu item:
//! nothing is checked at startup or in the background.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use tauri::menu::{MenuItem, MenuItemKind};
use tauri::{AppHandle, Manager, Wry};
use tauri_plugin_dialog::{
    DialogExt, MessageDialogBuilder, MessageDialogButtons, MessageDialogKind,
};
use tauri_plugin_updater::UpdaterExt;

pub const MENU_ID: &str = "check_for_updates";
const IDLE_LABEL: &str = "Check for Updates…";
// The plugin has no timeout by default, so a stalled connection leaves the menu disabled for good.
// reqwest's timeout covers the whole request until the body is read, so the download one is long
// enough to finish on a slow line
const CHECK_TIMEOUT: Duration = Duration::from_secs(30);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// Set once the new version is installed; the `RunEvent::Exit` handler then starts it
static RELAUNCH: AtomicBool = AtomicBool::new(false);

/// The menu item doubles as the progress display: nothing else is on screen during the download,
/// and keeping it disabled stops a second run from starting
struct UpdateMenu {
    busy: AtomicBool,
    /// Label and enabled state. `build_menu` runs again when the config is reloaded (possibly
    /// during a download) and makes a new item, so the state is kept here and applied to the item
    /// that is in the installed menu
    ui: Mutex<(String, bool)>,
    /// Set while the new version replaces the installed one; quitting then would leave no app
    installing: AtomicBool,
}

impl UpdateMenu {
    fn ui(&self) -> MutexGuard<'_, (String, bool)> {
        self.ui.lock().unwrap_or_else(|e| e.into_inner())
    }
}

fn ensure_state(app: &AppHandle) {
    if app.try_state::<UpdateMenu>().is_none() {
        app.manage(UpdateMenu {
            busy: AtomicBool::new(false),
            ui: Mutex::new((IDLE_LABEL.into(), true)),
            installing: AtomicBool::new(false),
        });
    }
}

pub fn menu_item(app: &AppHandle) -> tauri::Result<MenuItem<Wry>> {
    ensure_state(app);
    let (text, enabled) = app.state::<UpdateMenu>().ui().clone();
    MenuItem::with_id(app, MENU_ID, text, enabled, None::<&str>)
}

fn find_item(items: Vec<MenuItemKind<Wry>>) -> Option<MenuItem<Wry>> {
    items.into_iter().find_map(|item| match item {
        MenuItemKind::MenuItem(item) if item.id() == MENU_ID => Some(item),
        MenuItemKind::Submenu(submenu) => find_item(submenu.items().ok()?),
        _ => None,
    })
}

/// Runs on the main thread, where the menu calls do not wait on anything, and in order with
/// `set_menu` (which also runs there), so it always reaches the item that is shown
fn apply_on_main_thread(app: &AppHandle, change: Option<(String, bool)>) {
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || {
        let state = handle.state::<UpdateMenu>();
        let mut ui = state.ui();
        if let Some(change) = change {
            *ui = change;
        }
        if let Some(item) = handle.menu().and_then(|menu| find_item(menu.items().ok()?)) {
            let _ = item.set_text(&ui.0);
            let _ = item.set_enabled(ui.1);
        }
    });
}

fn show(app: &AppHandle, text: &str, enabled: bool) {
    apply_on_main_thread(app, Some((text.to_string(), enabled)));
}

/// Called after a rebuilt menu is installed: a label change between `menu_item` and `set_menu`
/// reached only the previous menu
pub fn refresh_menu(app: &AppHandle) {
    if app.try_state::<UpdateMenu>().is_some() {
        apply_on_main_thread(app, None);
    }
}

/// Whether quitting must wait because an update is being installed (held for a moment, without a
/// dialog)
pub fn installing(app: &AppHandle) -> bool {
    app.try_state::<UpdateMenu>()
        .is_some_and(|state| state.installing.load(Ordering::Acquire))
}

/// Without a parent, macOS shows a CFUserNotification system alert at a place unrelated to the
/// Queryfolio window (sometimes on another display). A sheet makes clear which window it is about
fn message(app: &AppHandle, text: String) -> MessageDialogBuilder<Wry> {
    let builder = app.dialog().message(text);
    match app.get_webview_window("main") {
        Some(window) => builder.parent(&window),
        None => builder,
    }
}

pub fn check(app: &AppHandle) {
    let Some(state) = app.try_state::<UpdateMenu>() else {
        return;
    };
    // Clicks queued before the item was disabled must not start a second run
    if state.busy.swap(true, Ordering::AcqRel) {
        return;
    }
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let outcome = run(&app).await;
        show(&app, IDLE_LABEL, true);
        app.state::<UpdateMenu>()
            .busy
            .store(false, Ordering::Release);
        if let Err(text) = outcome {
            message(&app, text)
                .title("Could not update Queryfolio")
                .kind(MessageDialogKind::Error)
                .show(|_| {});
        }
    });
}

async fn run(app: &AppHandle) -> Result<(), String> {
    show(app, "Checking for Updates…", false);

    let handle = app.clone();
    let update = app
        .updater_builder()
        .timeout(CHECK_TIMEOUT)
        // On Windows the plugin ends the process with std::process::exit after starting the
        // installer, so RunEvent::Exit (which stops the chat agents and saves the window
        // position) never comes
        .on_before_exit(move || {
            // On the main thread: off it, the plugin waits for the window while holding its lock,
            // which a window event on the main thread may be waiting for
            let (done, wait) = std::sync::mpsc::channel();
            let saver = handle.clone();
            let queued = handle.run_on_main_thread(move || {
                use tauri_plugin_window_state::{AppHandleExt, StateFlags};
                let _ = saver.save_window_state(StateFlags::all());
                let _ = done.send(());
            });
            if queued.is_ok() {
                let _ = wait.recv_timeout(Duration::from_secs(2));
            }
            crate::leave::save_files_blocking(&handle);
            crate::agent_process::stop_all_and_wait(&handle);
        })
        .build()
        .map_err(|e| format!("Could not check for updates: {e}"))?
        .check()
        .await
        .map_err(|e| format!("Could not check for updates: {e}"))?;
    let Some(mut update) = update else {
        let current = app.package_info().version.to_string();
        message(app, format!("Queryfolio {current} is the newest version."))
            .title("You're up to date")
            .kind(MessageDialogKind::Info)
            .show(|_| {});
        return Ok(());
    };

    // Outside an .app the plugin would replace the executable's whole directory (target/debug
    // for a development build)
    #[cfg(target_os = "macos")]
    if !runs_from_app_bundle() {
        return Err("This copy of Queryfolio does not run from Queryfolio.app, so it cannot be updated in place.".into());
    }

    let launch_args: Vec<String> = std::env::args().skip(1).collect();
    let installer_relaunches = !(cfg!(windows) && launched_with_route(&launch_args));
    let mut question = format!(
        "Queryfolio {} is available. You have {}.\n\nDownload it, install it and restart Queryfolio now?",
        update.version, update.current_version
    );
    if !installer_relaunches {
        update = update.restart_after_install(false);
        question.push_str(
            "\n\nQueryfolio will not reopen by itself this time: open it again once the installer has finished.",
        );
    }
    let dialog = message(app, question)
        .title("A new version of Queryfolio is available")
        .buttons(MessageDialogButtons::OkCancelCustom(
            "Install and Restart".into(),
            "Later".into(),
        ));
    let install = tauri::async_runtime::spawn_blocking(move || dialog.blocking_show())
        .await
        .unwrap_or(false);
    if !install {
        return Ok(());
    }
    if refuse_to_leave(app).await {
        return Ok(());
    }

    update.timeout = Some(DOWNLOAD_TIMEOUT);
    show(app, "Downloading Update…", false);
    let mut received: u64 = 0;
    let mut shown_percent = None;
    let bytes = update
        .download(
            |chunk, total| {
                received += chunk as u64;
                let Some(total) = total.filter(|t| *t > 0) else {
                    return;
                };
                let percent = (received * 100 / total).min(100);
                if shown_percent != Some(percent) {
                    shown_percent = Some(percent);
                    show(app, &format!("Downloading Update… {percent}%"), false);
                }
            },
            || show(app, "Installing Update…", false),
        )
        .await
        .map_err(|e| format!("Could not download Queryfolio {}: {e}", update.version))?;
    let version = update.version.clone();
    let state = app.state::<UpdateMenu>();
    // Set before the check below, so that a quit asked for from here on is held: on macOS the
    // installed bundle is moved away before the new one is moved in
    state.installing.store(true, Ordering::Release);
    // A transaction may have been begun during the download. Restarting drops its connection,
    // which rolls it back, so nothing is installed while one is open
    if let Some(reason) = crate::leave::blocking_update(app).await {
        state.installing.store(false, Ordering::Release);
        refuse(app, reason).await;
        return Ok(());
    }
    // On Windows this does not return on success: the plugin starts the NSIS installer (which
    // relaunches Queryfolio when it is done, unless turned off above) and exits the process
    let installed = tauri::async_runtime::spawn_blocking(move || update.install(bytes))
        .await
        .map_err(|e| e.to_string())
        .and_then(|result| result.map_err(|e| e.to_string()));
    state.installing.store(false, Ordering::Release);
    installed.map_err(|e| format!("Could not install Queryfolio {version}: {e}"))?;

    // The few moments between the check above and here are enough to begin one too. app.exit
    // is not held by the quit confirmation, so ask here instead of rolling it back unasked. What
    // was typed while installing is saved here
    if crate::leave::blocking_update(app).await.is_some() {
        message(
            app,
            format!(
                "Queryfolio {version} is installed, but in the meantime a manual transaction was begun, a \
                 result was edited or a query file could not be saved, so Queryfolio did not restart. \
                 The new version starts the next time you open Queryfolio."
            ),
        )
        .title("Restart Queryfolio to finish the update")
        .kind(MessageDialogKind::Info)
        .show(|_| {});
        return Ok(());
    }
    RELAUNCH.store(true, Ordering::Release);
    app.exit(0);
    Ok(())
}

/// Shows why the update has to wait when restarting would lose something (leave.rs)
async fn refuse_to_leave(app: &AppHandle) -> bool {
    let Some(reason) = crate::leave::blocking_update(app).await else {
        return false;
    };
    refuse(app, reason).await;
    true
}

async fn refuse(app: &AppHandle, reason: String) {
    let dialog = message(app, reason)
        .title("Queryfolio was not updated")
        .kind(MessageDialogKind::Warning)
        .buttons(MessageDialogButtons::Ok);
    let _ = tauri::async_runtime::spawn_blocking(move || dialog.blocking_show()).await;
}

/// Called from the `RunEvent::Exit` handler, after the plugins have handled it: single-instance
/// has removed its socket by then, so the new process does not hand itself over to this one.
///
/// `AppHandle::restart` is not used because it relaunches with this process's arguments: a launch
/// with `write <connection> <file> <content>` would write that content again over what was saved
/// since, and one with `open <path>` would reopen that file. Without arguments the new version
/// reopens the tabs that were open (the session restore).
pub fn relaunch_if_installed(app: &AppHandle) {
    if !RELAUNCH.load(Ordering::Acquire) {
        return;
    }
    app.cleanup_before_exit();
    // tauri's restart opens the bundle with `open -g`, which leaves the new window behind
    // whatever app comes to the front when this one quits
    #[cfg(target_os = "macos")]
    if let Some(bundle) = std::env::current_exe()
        .and_then(|path| path.canonicalize())
        .ok()
        .and_then(|exe| crate::cli_install::app_bundle(&exe))
    {
        let opened = std::process::Command::new("/usr/bin/open")
            .arg("-n")
            .arg(&bundle)
            .stdin(std::process::Stdio::null())
            .output();
        if opened.is_ok_and(|output| output.status.success()) {
            std::process::exit(0);
        }
    }
    let mut env = app.env();
    env.args_os.truncate(1);
    tauri::process::restart(&env);
}

#[cfg(target_os = "macos")]
fn runs_from_app_bundle() -> bool {
    std::env::current_exe()
        .and_then(|path| path.canonicalize())
        .is_ok_and(|exe| crate::cli_install::app_bundle(&exe).is_some())
}

/// Whether the launch arguments name something to open or write. The NSIS installer relaunches
/// with the launch arguments, and the plugin does not let them be replaced: a `write` would write
/// its content again (or recreate a file deleted since), and one whose connection is gone would
/// stop the launch.
fn launched_with_route(args: &[String]) -> bool {
    let scheme = format!("{}://", crate::router::URI_SCHEME);
    crate::router::route_from_cli_args(args).is_some()
        || args.iter().any(|arg| arg.starts_with(&scheme))
}

#[cfg(test)]
mod tests {
    use super::launched_with_route;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_plain_launch_is_relaunched_by_the_installer() {
        assert!(!launched_with_route(&args(&[])));
    }

    #[test]
    fn launches_that_open_or_write_are_not_replayed() {
        assert!(launched_with_route(&args(&[
            "write", "local", "a.sql", "SELECT 1"
        ])));
        assert!(launched_with_route(&args(&["write", "local", "a.sql"])));
        assert!(launched_with_route(&args(&["open", "/tmp/a.sql"])));
        assert!(launched_with_route(&args(&[
            "queryfolio://open/local/a.sql"
        ])));
    }
}

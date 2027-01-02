//! What has to happen before the app ends: quitting, closing the window, and the restart after an
//! update.
//!
//! The query files are saved first (CYBERNEURA-DEV-1763). Autosave runs a second after the last
//! keystroke, and the text lives in the page until then, so the page is asked to save and answers
//! with the files it could not save. Quitting then asks **once** about everything that would be
//! lost: those files, open manual transactions (CYBERNEURA-DEV-1398) and changes of the result
//! grid that were not submitted (CYBERNEURA-DEV-1657). With nothing to lose it just quits.
//!
//! An update does not ask: it refuses to start, or to restart the app, and says why
//! ([`blocking_update`]).
//!
//! The Dock's Quit, logging out and shutting down (`terminate:`) do not come through here.

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::Mutex;
use std::time::Duration;

use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_dialog::{
    DialogExt, MessageDialogButtons, MessageDialogKind, MessageDialogResult,
};
use tokio::sync::oneshot;

use crate::{update, AppState};

/// Received by the page (`+page.svelte`), which answers with `answer_leave_request`
const EVENT: &str = "save-before-leaving";

/// Far longer than writing the open query files takes. A page that does not answer must not make
/// the app impossible to quit, so the confirmation is shown then
const ANSWER_TIMEOUT: Duration = Duration::from_secs(10);

/// For a save whose outcome changes nothing any more
pub const LAST_SAVE_TIMEOUT: Duration = Duration::from_secs(2);

/// How many files the confirmation names
const MAX_NAMED_FILES: usize = 10;

/// The save requests the page has not answered yet, by id. Quitting and an update can ask at the
/// same time
#[derive(Default)]
pub struct LeaveState(Mutex<Requests>);

#[derive(Default)]
struct Requests {
    last_id: u64,
    waiting: HashMap<u64, oneshot::Sender<Vec<String>>>,
}

impl LeaveState {
    fn lock(&self) -> std::sync::MutexGuard<'_, Requests> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// The page's answer: the files whose edits could not be saved (empty = everything is saved)
#[tauri::command]
pub fn answer_leave_request(app: AppHandle, id: u64, unsaved: Vec<String>) {
    let waiting = app.state::<LeaveState>().lock().waiting.remove(&id);
    if let Some(answer) = waiting {
        let _ = answer.send(unsaved);
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Saved {
    /// The files that could not be saved
    Except(Vec<String>),
    /// The page did not answer: what it holds is unknown
    NoAnswer,
}

/// Has the page save every edited query file, and waits for the outcome
async fn save_files(app: &AppHandle, timeout: Duration) -> Saved {
    let ready = app.state::<AppState>().live.lock().unwrap().ready;
    if !ready || app.get_webview_window("main").is_none() {
        // No page that could hold an edit
        return Saved::Except(Vec::new());
    }
    let (answer, wait) = oneshot::channel();
    let id = {
        let state = app.state::<LeaveState>();
        let mut requests = state.lock();
        requests.last_id += 1;
        let id = requests.last_id;
        requests.waiting.insert(id, answer);
        id
    };
    if let Err(e) = app.emit_to("main", EVENT, id) {
        // Nobody will answer; the timeout below takes over
        eprintln!("[leave] could not ask the page to save the query files: {e}");
    }
    match tokio::time::timeout(timeout, wait).await {
        Ok(Ok(unsaved)) => Saved::Except(unsaved),
        _ => {
            app.state::<LeaveState>().lock().waiting.remove(&id);
            Saved::NoAnswer
        }
    }
}

/// Everything that ending the app now would lose
#[derive(Clone, Debug, PartialEq, Eq)]
struct Losses {
    files: Saved,
    /// Connections with an open manual transaction
    transactions: Vec<String>,
    /// Changes of the result grid waiting for Submit
    pending: u32,
}

impl Losses {
    fn none() -> Self {
        Losses {
            files: Saved::Except(Vec::new()),
            transactions: Vec::new(),
            pending: 0,
        }
    }

    /// Whether agreeing to lose `agreed` covers this. The confirmation is not tied to the window,
    /// so there may be new edits behind it by the time it is answered
    fn covered_by(&self, agreed: &Losses) -> bool {
        let files = match (&self.files, &agreed.files) {
            (_, Saved::NoAnswer) => true,
            (Saved::NoAnswer, _) => false,
            (Saved::Except(now), Saved::Except(agreed)) => now.iter().all(|f| agreed.contains(f)),
        };
        files
            && self
                .transactions
                .iter()
                .all(|name| agreed.transactions.contains(name))
            && self.pending <= agreed.pending
    }
}

async fn find_losses(app: &AppHandle) -> Losses {
    // First, as it takes the longest: the rest is then read as late as possible
    let files = save_files(app, ANSWER_TIMEOUT).await;
    let state = app.state::<AppState>();
    Losses {
        files,
        transactions: state
            .db
            .open_transactions()
            .await
            .into_iter()
            .map(|(name, _)| name)
            .collect(),
        pending: state.pending_changes.load(Ordering::SeqCst),
    }
}

/// "a.sql, b.sql and 3 more"
fn name_files(files: &[String]) -> String {
    let named = files[..files.len().min(MAX_NAMED_FILES)].join(", ");
    match files.len().saturating_sub(MAX_NAMED_FILES) {
        0 => named,
        more => format!("{named} and {more} more"),
    }
}

/// "1 change is waiting for Submit" / "3 changes are waiting for Submit"
fn pending_changes_phrase(count: u32) -> String {
    if count == 1 {
        "1 change is waiting for Submit".into()
    } else {
        format!("{count} changes are waiting for Submit")
    }
}

/// Text and quit button of the confirmation (there is something to lose)
fn quit_question(losses: &Losses) -> (String, &'static str) {
    let mut parts = Vec::new();
    match &losses.files {
        Saved::Except(files) if files.is_empty() => {}
        Saved::Except(files) => parts.push(format!(
            "Edits of these query files could not be saved: {}.\n\nQuitting discards them. If a \
             file was changed outside Queryfolio, choose Overwrite or Discard in the editor \
             toolbar first.",
            name_files(files)
        )),
        Saved::NoAnswer => parts.push(
            "The query files could not be saved: the window does not respond.\n\nQuitting \
             discards the edits made since the last save."
                .into(),
        ),
    }
    if !losses.transactions.is_empty() {
        parts.push(format!(
            "A manual transaction is open on: {}.\n\nQuitting rolls it back. Commit it from \
             the editor toolbar first to keep the changes.",
            losses.transactions.join(", ")
        ));
    }
    if losses.pending > 0 {
        parts.push(format!(
            "{} in the results pane.\n\nQuitting discards them.",
            pending_changes_phrase(losses.pending)
        ));
    }
    let button = if losses.transactions.is_empty() {
        "Discard and Quit"
    } else {
        "Roll Back and Quit"
    };
    (parts.join("\n\n"), button)
}

/// Whether the app must not end yet. Unless it may (everything was settled before), this starts
/// saving the query files in the background, and the app quits by itself once they are saved and
/// the user agreed to lose whatever could not be kept; Cancel keeps the app, the transactions and
/// the edits. Rolling back is the only way out of an open transaction: a commit nobody looked at
/// is not something to do on the way out. If the confirmation cannot be shown the app stays open,
/// and if the process dies anyway the server rolls back when the connections drop.
///
/// Also holds, without doing anything, for the moment an update replaces the installed app
/// (update.rs).
pub fn hold_exit(app: &AppHandle) -> bool {
    if update::installing(app) {
        return true;
    }
    if app.state::<AppState>().exit_confirmed.load(Ordering::SeqCst) {
        return false;
    }
    start(app, None);
    true
}

/// Whether the app is ending, or saving and asking before it does
#[cfg(target_os = "macos")]
pub fn in_progress(app: &AppHandle) -> bool {
    let state = app.state::<AppState>();
    state.exit_prompt_open.load(Ordering::SeqCst) || state.exit_confirmed.load(Ordering::SeqCst)
}

/// ⌘Q: with something to lose, asks about that and quits as [`hold_exit`] does. Otherwise `ask`
/// runs on the main thread and decides, so that the user is never asked twice
#[cfg(target_os = "macos")]
pub fn quit_or(app: &AppHandle, ask: impl FnOnce(&AppHandle) + Send + 'static) {
    if !update::installing(app) {
        start(app, Some(Box::new(ask)));
    }
}

type AskFirst = Box<dyn FnOnce(&AppHandle) + Send>;

fn start(app: &AppHandle, ask_first: Option<AskFirst>) {
    if app
        .state::<AppState>()
        .exit_prompt_open
        .swap(true, Ordering::SeqCst)
    {
        // Already saving or asking
        return;
    }
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let may_quit = settle(&app, ask_first.is_some()).await;
        let state = app.state::<AppState>();
        if may_quit == Settled::Quit {
            // Before the transactions are taken out: an update that finishes its download now
            // must see either them or this (blocking_update), or it would start replacing the
            // app while this quits. A second quit during the rollback then quits at once, and the
            // server rolls back when the connections drop
            state.exit_confirmed.store(true, Ordering::SeqCst);
        }
        state.exit_prompt_open.store(false, Ordering::SeqCst);
        match may_quit {
            Settled::Quit => {
                if !state.db.open_transactions().await.is_empty() {
                    state.db.rollback_all_transactions().await;
                    // Each ROLLBACK may take seconds, with the window still usable
                    let _ = save_files(&app, LAST_SAVE_TIMEOUT).await;
                }
                app.exit(0);
            }
            Settled::NothingToLose => {
                if let Some(ask) = ask_first {
                    let handle = app.clone();
                    let _ = app.run_on_main_thread(move || ask(&handle));
                }
            }
            Settled::Stay => {}
        }
    });
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Settled {
    Quit,
    /// Only with `stop_if_clean`: nothing would be lost, and nothing was asked
    NothingToLose,
    Stay,
}

async fn settle(app: &AppHandle, stop_if_clean: bool) -> Settled {
    let mut agreed = Losses::none();
    loop {
        let losses = find_losses(app).await;
        if losses.transactions.is_empty() && app.state::<AppState>().db.transaction_ending() {
            // A COMMIT / ROLLBACK in flight: let it finish, so its outcome is shown
            show(
                app,
                "A COMMIT or ROLLBACK is still running. Quit again once it has finished.".into(),
                MessageDialogKind::Info,
                MessageDialogButtons::Ok,
            )
            .await;
            return Settled::Stay;
        }
        if losses.covered_by(&agreed) {
            return if stop_if_clean && agreed == Losses::none() {
                Settled::NothingToLose
            } else {
                Settled::Quit
            };
        }
        let (text, quit_button) = quit_question(&losses);
        let choice = show(
            app,
            text,
            MessageDialogKind::Warning,
            MessageDialogButtons::OkCancelCustom(quit_button.into(), "Cancel".into()),
        )
        .await;
        if !matches!(&choice, MessageDialogResult::Custom(label) if label == quit_button) {
            return Settled::Stay;
        }
        if losses.files == Saved::NoAnswer {
            // Asking the page again would only wait for the timeout again
            return Settled::Quit;
        }
        // Once more: the window was usable behind the dialog, and what was typed there is not
        // part of what the user agreed to lose
        agreed = losses;
    }
}

async fn show(
    app: &AppHandle,
    text: String,
    kind: MessageDialogKind,
    buttons: MessageDialogButtons,
) -> MessageDialogResult {
    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        app.dialog()
            .message(text)
            .title("Quit Queryfolio")
            .kind(kind)
            .buttons(buttons)
            .blocking_show_with_result()
    })
    .await
    .unwrap_or_default()
}

/// Why an update must not restart the app now, or None. Saves the query files on the way.
/// Restarting drops the connections, which rolls open manual transactions back, and the pending
/// changes of the result grid, without the confirmation that quitting shows
pub async fn blocking_update(app: &AppHandle) -> Option<String> {
    let losses = find_losses(app).await;
    let state = app.state::<AppState>();
    // Read after the save, which takes long enough to begin quitting. In this order: `start` sets
    // exit_confirmed before it clears exit_prompt_open, so one of them is always seen
    if state.exit_prompt_open.load(Ordering::SeqCst) || state.exit_confirmed.load(Ordering::SeqCst)
    {
        return Some(
            "Queryfolio is quitting, or asking whether to quit. Choose Check for Updates… again \
             if it stays open."
                .into(),
        );
    }
    if state.db.transaction_ending() && losses.transactions.is_empty() {
        return Some(
            "A COMMIT or ROLLBACK is still running. Choose Check for Updates… again once it has \
             finished."
                .into(),
        );
    }
    update_refusal(&losses)
}

fn update_refusal(losses: &Losses) -> Option<String> {
    if !losses.transactions.is_empty() {
        return Some(format!(
            "A manual transaction is open on: {}. Commit or roll it back from the editor toolbar, \
             then choose Check for Updates… again.",
            losses.transactions.join(", ")
        ));
    }
    if losses.pending > 0 {
        return Some(format!(
            "{} in the results pane. Submit or cancel them, then choose Check for Updates… again.",
            pending_changes_phrase(losses.pending)
        ));
    }
    match &losses.files {
        Saved::Except(files) if files.is_empty() => None,
        Saved::Except(files) => Some(format!(
            "Edits of these query files could not be saved: {}. If a file was changed outside \
             Queryfolio, choose Overwrite or Discard in the editor toolbar, then choose Check for \
             Updates… again.",
            name_files(files)
        )),
        Saved::NoAnswer => Some(
            "The query files could not be saved: the window does not respond. Choose Check for \
             Updates… again once it does."
                .into(),
        ),
    }
}

/// A last save right before the process ends without coming through [`hold_exit`] (the installer
/// hand-off on Windows). Must not be called on the main thread, which the page's answer needs
pub fn save_files_blocking(app: &AppHandle) {
    let _ = tauri::async_runtime::block_on(save_files(app, LAST_SAVE_TIMEOUT));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    fn losses(files: &[&str], transactions: &[&str], pending: u32) -> Losses {
        Losses {
            files: Saved::Except(names(files)),
            transactions: names(transactions),
            pending,
        }
    }

    #[test]
    fn the_question_names_what_is_lost() {
        let (text, button) = quit_question(&losses(&[], &["shop", "log"], 0));
        assert!(text.contains("open on: shop, log."), "{text}");
        assert!(!text.contains("Submit"), "{text}");
        assert!(!text.contains("query files"), "{text}");
        assert_eq!(button, "Roll Back and Quit");

        let (text, button) = quit_question(&losses(&[], &[], 1));
        assert!(text.starts_with("1 change is waiting for Submit"), "{text}");
        assert!(!text.contains("transaction"), "{text}");
        assert_eq!(button, "Discard and Quit");

        let (text, button) = quit_question(&losses(&["a.sql (shop)"], &["shop"], 3));
        assert!(text.contains("could not be saved: a.sql (shop)."), "{text}");
        assert!(text.contains("open on: shop."), "{text}");
        assert!(text.contains("3 changes are waiting for Submit"), "{text}");
        assert_eq!(button, "Roll Back and Quit");

        let (text, button) = quit_question(&Losses {
            files: Saved::NoAnswer,
            ..Losses::none()
        });
        assert!(text.contains("does not respond"), "{text}");
        assert_eq!(button, "Discard and Quit");
    }

    #[test]
    fn a_long_list_of_files_is_cut() {
        let files: Vec<String> = (1..=MAX_NAMED_FILES + 2)
            .map(|n| format!("{n}.sql"))
            .collect();
        assert!(name_files(&files).ends_with("10.sql and 2 more"));
        assert_eq!(name_files(&files[..2]), "1.sql, 2.sql");
    }

    #[test]
    fn only_new_losses_are_asked_about_again() {
        assert!(Losses::none().covered_by(&Losses::none()));
        assert!(!losses(&["a.sql"], &[], 0).covered_by(&Losses::none()));

        let agreed = losses(&["a.sql"], &["shop"], 2);
        assert!(agreed.covered_by(&agreed));
        assert!(losses(&[], &["shop"], 1).covered_by(&agreed));
        assert!(!losses(&["b.sql"], &["shop"], 2).covered_by(&agreed));
        assert!(!losses(&["a.sql"], &["log"], 2).covered_by(&agreed));
        assert!(!losses(&["a.sql"], &["shop"], 3).covered_by(&agreed));
        let silent = Losses {
            files: Saved::NoAnswer,
            ..Losses::none()
        };
        assert!(!silent.covered_by(&agreed));
        assert!(Losses::none().covered_by(&silent));
    }

    #[test]
    fn an_update_waits_for_every_kind_of_loss() {
        assert_eq!(update_refusal(&Losses::none()), None);
        let refusal = |l: &Losses| update_refusal(l).unwrap();
        assert!(refusal(&losses(&["a.sql"], &[], 0)).contains("could not be saved: a.sql."));
        assert!(refusal(&losses(&[], &["shop"], 0)).contains("open on: shop."));
        assert!(refusal(&losses(&[], &[], 1)).contains("1 change is waiting"));
        assert!(refusal(&Losses {
            files: Saved::NoAnswer,
            ..Losses::none()
        })
        .contains("does not respond"));
    }
}

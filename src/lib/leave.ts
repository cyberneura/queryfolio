/// Saving the query files before the app quits or restarts (CYBERNEURA-DEV-1763; the other side
/// is src-tauri/src/leave.rs).

export interface LeavingTab {
  connection: string;
  file: string;
  dirty: boolean;
  conflicted?: boolean;
}

/// A save does not always finish the job on the first try: an autosave that was still writing makes
/// this one find different content on disk, and typing during the write leaves the tab dirty
const MAX_PASSES = 3;

/// Saves every edited tab and returns the files that still have unsaved edits, for the
/// confirmation. `tabs` is read again on every pass. A tab in conflict with an external change is
/// not saved (that would overwrite the change); it is reported.
export const saveBeforeLeaving = async <T extends LeavingTab>(
  tabs: () => readonly T[],
  save: (tab: T) => Promise<unknown>,
): Promise<string[]> => {
  for (let pass = 0; pass < MAX_PASSES; pass++) {
    const edited = tabs().filter((tab) => tab.dirty && !tab.conflicted);
    if (edited.length === 0) {
      break;
    }
    for (const tab of edited) {
      // Closed or saved by someone else while the earlier ones were written
      if (tab.dirty && !tab.conflicted && tabs().includes(tab)) {
        await save(tab);
      }
    }
  }
  return tabs()
    .filter((tab) => tab.dirty || tab.conflicted)
    .map((tab) => `${tab.file} (${tab.connection})`);
};

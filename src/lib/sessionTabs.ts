// Which query files were open, so that the next launch can reopen them (CYBERNEURA-DEV-1538).
//
// Only names are kept: the connection name, the file name, the tab order and which tab was
// active. The SQL itself is in the query files (autosaved), connections are not opened by the
// restore, and nothing about Writable, manual transactions or result tabs is remembered.
//
// This is per machine (localStorage), not config.yml: the config can be shared between machines
// through `config_override_command`, and "what I had open here" is not a shared setting.

/// localStorage key of the saved tab list
export const SESSION_TABS_KEY = "queryfolio.session.tabs";
/// localStorage key of the on / off setting ("0" = off; anything else, or absent, = on)
export const RESTORE_TABS_KEY = "queryfolio.session.restoreTabs";

/// More tabs than this are not saved / restored (a corrupt or hand-edited value must not make
/// the launch read thousands of files)
export const MAX_SESSION_TABS = 200;

export interface SessionTab {
  connection: string;
  file: string;
}

export interface SavedSession {
  version: 1;
  /// Open tabs in tab-bar order
  tabs: SessionTab[];
  /// The tab that was active on each connection (a list, not an object keyed by connection name:
  /// a connection may be called `__proto__`)
  activeByConnection: SessionTab[];
  /// The tab that was active when the app quit
  active: SessionTab | null;
}

/// The part of an editor tab this module needs
export interface OpenTab {
  id: number;
  connection: string;
  file: string;
}

/// Whether tabs are restored at launch. On unless explicitly turned off.
export const restoreEnabled = (stored: string | null | undefined): boolean => stored !== "0";

/// The session to save for the current tabs.
export const buildSession = (
  tabs: readonly OpenTab[],
  lastActiveByConnection: ReadonlyMap<string, number>,
  activeTabId: number | null,
): SavedSession => {
  const kept = tabs.slice(0, MAX_SESSION_TABS);
  // Over the cap, the active tab still comes back: it takes the last kept place
  const activeTab = activeTabId == null ? undefined : tabs.find((t) => t.id === activeTabId);
  if (activeTab && !kept.includes(activeTab)) {
    kept[kept.length - 1] = activeTab;
  }
  const byId = new Map(kept.map((t) => [t.id, t]));
  const activeByConnection: SessionTab[] = [];
  for (const [connection, id] of lastActiveByConnection) {
    const tab = byId.get(id);
    if (tab && tab.connection === connection) {
      activeByConnection.push({ connection, file: tab.file });
    }
  }
  const active = activeTabId == null ? null : (byId.get(activeTabId) ?? null);
  return {
    version: 1,
    tabs: kept.map((t) => ({ connection: t.connection, file: t.file })),
    activeByConnection,
    active: active ? { connection: active.connection, file: active.file } : null,
  };
};

const isName = (v: unknown): v is string => typeof v === "string" && v.length > 0 && v.length <= 1024;

const parseTab = (v: unknown): SessionTab | null => {
  if (typeof v !== "object" || v === null) return null;
  const { connection, file } = v as Record<string, unknown>;
  return isName(connection) && isName(file) ? { connection, file } : null;
};

/// Reads a stored session. Anything that is not a session this version wrote is null (= nothing
/// to restore); single malformed entries are dropped.
export const parseSession = (raw: string | null | undefined): SavedSession | null => {
  if (!raw) return null;
  let data: unknown;
  try {
    data = JSON.parse(raw);
  } catch {
    return null;
  }
  if (typeof data !== "object" || data === null) return null;
  const obj = data as Record<string, unknown>;
  if (obj.version !== 1 || !Array.isArray(obj.tabs)) return null;
  const tabs: SessionTab[] = [];
  const seen = new Set<string>();
  for (const entry of obj.tabs) {
    if (tabs.length >= MAX_SESSION_TABS) break;
    const tab = parseTab(entry);
    if (!tab) continue;
    // A file is open in at most one tab per connection
    const key = `${tab.connection}\u0001${tab.file}`;
    if (seen.has(key)) continue;
    seen.add(key);
    tabs.push(tab);
  }
  const activeByConnection: SessionTab[] = [];
  if (Array.isArray(obj.activeByConnection)) {
    const connections = new Set<string>();
    for (const entry of obj.activeByConnection.slice(0, MAX_SESSION_TABS)) {
      const tab = parseTab(entry);
      if (!tab || connections.has(tab.connection)) continue;
      connections.add(tab.connection);
      activeByConnection.push(tab);
    }
  }
  return { version: 1, tabs, activeByConnection, active: parseTab(obj.active) };
};

export interface RestorePlan {
  /// Tabs to reopen, in order (their connection is still in the config)
  tabs: SessionTab[];
  /// Saved tabs whose connection is gone from the config
  skipped: number;
}

/// Drops the tabs whose connection no longer exists. Whether the file still exists is only
/// known when it is read.
export const planRestore = (
  session: SavedSession,
  connectionNames: readonly string[],
): RestorePlan => {
  const known = new Set(connectionNames);
  const tabs = session.tabs.filter((t) => known.has(t.connection));
  return { tabs, skipped: session.tabs.length - tabs.length };
};

/// Which of the reopened tabs to show: the one that was active, else the last reopened tab of
/// the connection that was active, else the last reopened tab. Null when nothing was reopened.
export const pickActive = (
  session: SavedSession,
  reopened: readonly SessionTab[],
): SessionTab | null => {
  if (reopened.length === 0) return null;
  const same = (a: SessionTab, b: SessionTab) => a.connection === b.connection && a.file === b.file;
  const active = session.active;
  if (active) {
    const exact = reopened.find((t) => same(t, active));
    if (exact) return exact;
    const sameConnection = reopened.filter((t) => t.connection === active.connection);
    if (sameConnection.length > 0) return sameConnection[sameConnection.length - 1];
  }
  return reopened[reopened.length - 1];
};

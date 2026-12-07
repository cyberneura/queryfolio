// Live elapsed time in the PROCESS LIST pane (CYBERNEURA-DEV-1506).
//
// The server reports each process's elapsed seconds only when the list is fetched (every few
// seconds with Auto refresh). Between fetches the pane adds the seconds that passed on the client
// since that fetch, so the counter keeps ticking. The next fetch replaces the value with the
// server's, which may jump forward or back by a second or two; that is accepted.

/// Seconds to show for a process: the fetched value plus the whole seconds since the fetch
/// (`fetchedAtMs` / `nowMs` from the same clock; the pane uses performance.now()).
/// `null` (the server did not report a time) stays `null`. A clock that moved backwards adds nothing.
export function liveElapsedSecs(
  fetchedSecs: number | null,
  fetchedAtMs: number | null,
  nowMs: number,
): number | null {
  if (fetchedSecs === null) return null;
  if (fetchedAtMs === null) return fetchedSecs;
  const passed = Math.floor((nowMs - fetchedAtMs) / 1000);
  return fetchedSecs + Math.max(0, passed);
}

// The build time as the About dialog shows it, below the version (CYBERNEURA-DEV-1461):
// "(2026-12-03 10:20 JST)", in the time zone of the machine showing it.

function pad(value: number): string {
  return String(value).padStart(2, "0");
}

/**
 * The WebView's short name for the local time zone at `date`. It is an abbreviation only where the
 * display language has one (`PST` in US English); elsewhere it is an offset (`GMT+9`). Used where
 * the OS gives none (Windows).
 */
export function zoneName(date: Date): string {
  const parts = new Intl.DateTimeFormat(undefined, { timeZoneName: "short" }).formatToParts(date);
  return parts.find((part) => part.type === "timeZoneName")?.value ?? "";
}

/**
 * `(2026-12-03 10:20 JST)`: `date` in this machine's time zone, to the minute. `zone` is the
 * abbreviation the app got from the OS (`tm_zone`); where it got none, the WebView's name for the
 * zone stands in.
 */
export function builtLine(
  date: Date,
  zone: string | null,
  fallbackZone: (date: Date) => string = zoneName,
): string {
  const day = `${date.getFullYear()}-${pad(date.getMonth() + 1)}-${pad(date.getDate())}`;
  const time = `${pad(date.getHours())}:${pad(date.getMinutes())}`;
  const name = zone || fallbackZone(date);
  return `(${[day, time, name].filter((part) => part !== "").join(" ")})`;
}

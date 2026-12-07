/*
 * Dates read in UTC with fixed English formats, so the server and the browser render the same
 * text and hydration matches whatever the reader's locale and zone.
 */
const DATE = new Intl.DateTimeFormat("en", { dateStyle: "medium", timeZone: "UTC" });
const DATE_TIME = new Intl.DateTimeFormat("en", { dateStyle: "medium", timeStyle: "short", timeZone: "UTC" });
const MONTH = new Intl.DateTimeFormat("en", { month: "long", year: "numeric", timeZone: "UTC" });

const RELATIVE = {
  long: new Intl.RelativeTimeFormat("en", { numeric: "auto" }),
  narrow: new Intl.RelativeTimeFormat("en", { style: "narrow", numeric: "auto" }),
};

const UNITS = [
  [31536000, "year"],
  [2592000, "month"],
  [604800, "week"],
  [86400, "day"],
  [3600, "hour"],
  [60, "minute"],
] as const;

export type RelativeStyle = keyof typeof RELATIVE;

/** "Mar 4, 2026". */
export function formatDate(value: string): string {
  return DATE.format(new Date(value));
}

/** "Mar 4, 2026, 2:05 PM UTC". */
export function formatDateTime(value: string): string {
  return `${DATE_TIME.format(new Date(value))} UTC`;
}

/** "March 2026". */
export function formatMonth(value: string): string {
  return MONTH.format(new Date(value));
}

/** How long before `now` the time `value` was: "3 days ago", or "3d ago" narrow. */
export function relativeTime(value: string, now = Date.now(), style: RelativeStyle = "long"): string {
  const seconds = Math.max(0, Math.floor((now - new Date(value).getTime()) / 1000));
  const unit = UNITS.find(([length]) => seconds >= length);
  return unit ? RELATIVE[style].format(-Math.floor(seconds / unit[0]), unit[1]) : "just now";
}

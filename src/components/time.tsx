import { formatDate, formatDateTime, formatMonth, relativeTime } from "@/lib/time";

type TimeFormat = "relative" | "narrow" | "date" | "dateTime" | "month";

const absolute = { date: formatDate, dateTime: formatDateTime, month: formatMonth };

/**
 * The time `value` (ISO 8601): relative to `now` by default ("3 days ago", narrow "3d ago"), with
 * the exact time on hover, or as a date. Pass one `now` to every relative time on a page so they agree.
 */
export function Time({ value, format = "relative", now, prefix, className }: {
  value: string; format?: TimeFormat; now?: number; prefix?: string; className?: string;
}) {
  const relative = format === "relative" || format === "narrow";
  const text = relative ? relativeTime(value, now, format === "narrow" ? "narrow" : "long") : absolute[format](value);
  return (
    // A relative time moves on between the server render and hydration.
    <time dateTime={value} title={relative ? formatDateTime(value) : undefined} className={className} suppressHydrationWarning={relative}>
      {prefix ? `${prefix} ${text}` : text}
    </time>
  );
}

import { HTML_ENTITIES } from "@/lib/html-entities.generated";

const NAMED = new Map<string, string>();
for (let words = HTML_ENTITIES.split(" "), at = 0; at < words.length; at += 2) NAMED.set(words[at], words[at + 1]);

/** The character of an entity such as `&amp;` or `&#38;`; one that HTML doesn't have as it is. */
export function decodeEntity(entity: string): string {
  const body = entity.slice(1, -1);
  if (!body.startsWith("#")) return NAMED.get(body) ?? entity;
  const digits = /^#(?:[xX]([\da-fA-F]{1,6})|(\d{1,7}))$/.exec(body);
  if (digits === null) return entity;
  const code = digits[1] ? Number.parseInt(digits[1], 16) : Number.parseInt(digits[2], 10);
  const character = code > 0 && code <= 0x10ffff && (code < 0xd800 || code > 0xdfff);
  return character ? String.fromCodePoint(code) : "\ufffd";
}

/** `text` without its backslash escapes and entities, as the address or title of a link has them. */
export function unescapeMarkdown(text: string): string {
  return text.replace(/\\([!-/:-@[-`{-~])|&(?:#\d{1,7}|#[xX][\da-fA-F]{1,6}|\w{2,31});/g, (entity, escaped?: string) =>
    escaped ?? decodeEntity(entity),
  );
}

import * as React from "react";
import type { SyntaxNode } from "@lezer/common";

import {
  TypographyBlockquote,
  TypographyH1,
  TypographyH2,
  TypographyH3,
  TypographyH4,
  TypographyInlineCode,
  TypographyLink,
  TypographyList,
  TypographyP,
  TypographyTable,
} from "@/components/ui/typography";
import { decodeEntity } from "@/lib/html-entities";
import { type LinkDestination, MARKS, type MarkdownDocument, readMarkdown, sourceOf } from "@/lib/markdown";

/**
 * Renders Markdown (CommonMark with GitHub's tables, task lists, strikethrough and autolinks)
 * as React elements. Raw HTML is never rendered as HTML: HTML blocks and tags show as text and
 * HTML comments are left out, so a document can't run script or restyle the page. Footnotes show
 * as they are written, and a link to another scheme than `http`, `https` and `mailto` shows its
 * text only. A text that `readMarkdown` refuses shows as it is, with a line that says why.
 *
 * `resolveLink` and `resolveImage` turn a relative URL of the document into one the page can
 * use; they give `null` for a URL that must not be followed. A link to something that doesn't
 * exist can be marked as such (`MissingLink`). Absolute `http`, `https` and `mailto` URLs are kept
 * as they are, and so are `#` anchors, unless `anchorPrefix` is set: then each heading gets an ID,
 * its text as GitHub spells it after the prefix, and the anchors lead there. The prefix keeps the
 * IDs that a document chooses apart from those of the page and from the browser's globals.
 */
export function Markdown({
  text,
  resolveLink,
  resolveImage,
  anchorPrefix,
}: {
  /** What `readMarkdown` made of the text, if the page had to know something of it before. */
  text: string | MarkdownDocument;
  resolveLink: (url: string) => LinkTarget;
  resolveImage: (url: string) => string | null;
  anchorPrefix?: string;
}) {
  const { text: source, tree, links } = typeof text === "string" ? readMarkdown(text) : text;
  if (tree === null) return <PlainText text={source} />;
  const context: Context = {
    text: source,
    links,
    resolveLink,
    resolveImage,
    anchorPrefix,
    anchors: new Map(),
    room: { left: BASE_ROOM + ROOM_PER_CHARACTER * source.length },
  };
  return <div className="min-w-0 break-words">{blocks(tree.topNode, context)}</div>;
}

function PlainText({ text }: { text: string }) {
  return (
    <div className="min-w-0">
      <p className="mb-3 text-label text-muted-foreground">
        This is shown as plain text, because formatting it would take too long.
      </p>
      <pre className="font-mono text-[13px]/[20px] whitespace-pre-wrap wrap-anywhere text-foreground">{text}</pre>
    </div>
  );
}

/** A link to something that doesn't exist; `href` is where it would be, if it can be anywhere. */
export type MissingLink = { missing: true; href: string | null };

export type LinkTarget = string | MissingLink | null;

/** The relative URLs of the links and images of a document, as `resolveLink` and `resolveImage` get them. */
export function relativeTargets({ links }: MarkdownDocument): string[] {
  // Many links can share one destination, whose address may be long.
  const targets = new Set<string>();
  for (const { url } of new Set(links.values())) if (isRelative(url)) targets.add(url);
  return [...targets];
}

/** Whether a document starts with a heading of level 1. */
export function hasTitle({ tree }: MarkdownDocument): boolean {
  let first = tree?.topNode.firstChild;
  while (first?.name === "CommentBlock") first = first.nextSibling;
  return first?.name === "ATXHeading1" || first?.name === "SetextHeading1";
}

/*
 * The characters that a page may have beyond its text and the markup of it. A short label can name a
 * long definition many times, a relative address becomes a whole one, and a short row of a wide table
 * gets a cell for each column. Without room, a link or an image shows its source, and a row ends early.
 */
const BASE_ROOM = 100_000;
const ROOM_PER_CHARACTER = 10;
const EMPTY_CELL = 30;

type Context = {
  text: string;
  links: ReadonlyMap<number, LinkDestination>;
  resolveLink: (url: string) => LinkTarget;
  resolveImage: (url: string) => string | null;
  anchorPrefix: string | undefined;
  /** How often each heading ID was used so far. */
  anchors: Map<string, number>;
  room: { left: number };
  /** Inside a link, where an address is no link of its own. */
  linked?: boolean;
  /** Inside a table, where `\|` is a `|` also in code. */
  table?: boolean;
};

const ABSOLUTE = /^(https?:|mailto:)/i;
const SCHEME = /^[a-z][a-z0-9+.-]*:/i;

/** Whether `value` is relative to the document. `//host` is protocol-relative. */
function isRelative(value: string): boolean {
  return value !== "" && !value.startsWith("#") && !SCHEME.test(value) && !value.startsWith("//");
}

function url<T>(value: string, resolve: (url: string) => T): T | string | null {
  if (value.startsWith("#") || ABSOLUTE.test(value)) return value;
  // Any other scheme (javascript:, data:, file:) is refused, and so is another host.
  return isRelative(value) ? resolve(value) : null;
}

/* Whether there is room for `size` more characters. Once there isn't, there never is again. */
function fits({ room }: Context, size: number): boolean {
  if (room.left >= 0) room.left -= Math.max(0, size);
  return room.left >= 0;
}

/* Where the link or image `node` leads: `null` for nowhere, `undefined` without room for it. */
function targetOf<T extends LinkTarget>(node: SyntaxNode, context: Context, resolve: (url: string) => T): T | string | null | undefined {
  const target = context.links.get(node.from);
  if (target === undefined) return null;
  // First, as reading a long address takes time too.
  if (!fits(context, target.url.length + (target.title?.length ?? 0) - (node.to - node.from))) return undefined;
  const found = url(target.url, resolve);
  const shown: LinkTarget = found;
  const href = typeof shown === "string" ? shown : shown?.href;
  return fits(context, (href?.length ?? 0) - target.url.length) ? found : undefined;
}

const EMAIL = /^[\w.+-]+@[\w-]+(\.[\w-]+)+$/;

/*
 * The target of an autolink, as GitHub reads one: an `http`, `https` or `mailto` URL as it is, a
 * bare `www.` address on `https`, a bare email address as `mailto`. It is never a path of the
 * repository, and any other scheme is refused.
 */
function autolink(raw: string): string | null {
  if (ABSOLUTE.test(raw)) return raw;
  if (/^www\./i.test(raw)) return `https://${raw}`;
  if (EMAIL.test(raw)) return `mailto:${raw}`;
  return null;
}

function children(node: SyntaxNode): SyntaxNode[] {
  const nodes: SyntaxNode[] = [];
  for (let child = node.firstChild; child; child = child.nextSibling) nodes.push(child);
  return nodes;
}

/* The block-level children of a container: text between them is only whitespace. */
function blocks(node: SyntaxNode, context: Context): React.ReactNode[] {
  return children(node)
    .filter((child) => !MARKS.has(child.name))
    .map((child, index) => block(child, context, index));
}

const HEADINGS = [TypographyH1, TypographyH2, TypographyH3, TypographyH4, TypographyH4, TypographyH4];

function block(node: SyntaxNode, context: Context, key: number): React.ReactNode {
  const name = node.name;
  const heading = /^(?:ATX|Setext)Heading(\d)$/.exec(name);
  if (heading) {
    const Heading = HEADINGS[Number(heading[1]) - 1];
    return (
      <Heading key={key} id={headingId(node, context)} className="mt-6 first:mt-0">
        {inline(node, context)}
      </Heading>
    );
  }
  switch (name) {
    case "Paragraph":
      return <TypographyP key={key}>{inline(node, context)}</TypographyP>;
    case "Blockquote":
      return <TypographyBlockquote key={key}>{blocks(node, context)}</TypographyBlockquote>;
    case "BulletList":
      return <TypographyList key={key}>{listItems(node, context)}</TypographyList>;
    case "OrderedList": {
      const start = Number.parseInt(context.text.slice(node.from, node.from + 10), 10);
      return (
        <ol
          key={key}
          start={Number.isFinite(start) && start !== 1 ? start : undefined}
          className="my-4 ms-6 list-decimal text-body text-foreground marker:text-muted-foreground [&>li]:mt-2 [&>li]:ps-1"
        >
          {listItems(node, context)}
        </ol>
      );
    }
    case "FencedCode":
    case "CodeBlock": {
      const code = codeOf(node, context.text);
      return (
        <pre
          key={key}
          className="my-4 overflow-x-auto rounded-md border bg-secondary/50 p-3 font-mono text-[13px]/[20px] text-foreground first:mt-0"
        >
          <code>{code}</code>
        </pre>
      );
    }
    case "HorizontalRule":
      return <hr key={key} className="my-6 border-border" />;
    case "Table":
      return table(node, context, key);
    case "HTMLBlock":
    case "CommentBlock": {
      const html = sourceOf(context.text, node).replace(/<!--(?:-?>|[^]*?(?:-->|$))/g, "");
      if (html.trim() === "") return null;
      return (
        <TypographyP key={key} className="whitespace-pre-wrap font-mono text-label text-muted-foreground">
          {html}
        </TypographyP>
      );
    }
    case "LinkReference": {
      const source = sourceOf(context.text, node);
      return source.startsWith("[^") ? <TypographyP key={key}>{source}</TypographyP> : null;
    }
    case "ProcessingInstructionBlock":
      return null;
    default:
      return <TypographyP key={key}>{inline(node, context)}</TypographyP>;
  }
}

/* The text of a code block. The lines of a fenced one lose as much indentation as its fence has. */
function codeOf(node: SyntaxNode, text: string): string {
  const parts = node.getChildren("CodeText");
  const code = parts.map((part) => text.slice(part.from, part.to)).join("");
  if (node.name !== "FencedCode") return code;
  // Where the first line that isn't empty starts. A part can have several lines.
  let start = -1;
  for (const { from, to } of parts) {
    start = from;
    while (start < to && text[start] === "\n") start++;
    if (start < to) break;
  }
  if (start < 0) return code;
  const column = (at: number) => at - text.lastIndexOf("\n", at - 1);
  const indentation = Math.min(3, column(node.from) - column(start));
  return indentation > 0 ? code.replace(new RegExp(`^ {1,${indentation}}`, "gm"), "") : code;
}

/* The ID of a heading: its text in lower case, without punctuation, with `-` for each space, and a
 * number after one that was used before, as on GitHub. */
function headingId(node: SyntaxNode, context: Context): string | undefined {
  if (context.anchorPrefix === undefined) return undefined;
  const slug = plainText(node, context.text)
    .trim()
    .toLowerCase()
    .replace(/[^\p{L}\p{M}\p{N}\p{Pc}\- ]/gu, "")
    .replaceAll(" ", "-");
  const used = context.anchors.get(slug) ?? 0;
  context.anchors.set(slug, used + 1);
  return `${context.anchorPrefix}${used === 0 ? slug : `${slug}-${used}`}`;
}

/* The text of `node` as a reader sees it, without its markup and, for a link or an image, with its
 * label only. */
function plainText(node: SyntaxNode, source: string): string {
  let { from: at, to } = node;
  if (node.name === "Link" || node.name === "Image") {
    const [open, close] = node.getChildren("LinkMark");
    at = open?.to ?? at;
    to = close?.from ?? to;
  }
  let output = "";
  for (const child of children(node)) {
    if (child.from < at || child.to > to) continue;
    output += source.slice(at, child.from);
    at = child.to;
    if (MARKS.has(child.name)) continue;
    if (child.name === "Escape") output += source.slice(child.from + 1, child.to);
    else if (child.name === "Entity") output += decodeEntity(source.slice(child.from, child.to));
    else output += plainText(child, source);
  }
  return output + source.slice(at, to);
}

/* The items of a list. Without an empty line between the items or in one, their paragraphs are only text. */
function listItems(list: SyntaxNode, context: Context): React.ReactNode[] {
  const items = list.getChildren("ListItem").map((item) => children(item).filter((child) => !MARKS.has(child.name)));
  const parts = items.flat();
  const tight = parts.every((part, index) => {
    const before = parts[index - 1];
    return before === undefined || !/\n[ \t>]*\n/.test(context.text.slice(before.to, part.from));
  });
  return items.map((item, index) => (
    <li key={index}>
      {item.map((child, at) => {
        if (child.name === "Task") return task(child, context, at);
        if (child.name === "Paragraph" && tight) {
          return <React.Fragment key={at}>{inline(child, context)}</React.Fragment>;
        }
        return block(child, context, at);
      })}
    </li>
  ));
}

function task(node: SyntaxNode, context: Context, key: number): React.ReactNode {
  const marker = node.getChild("TaskMarker");
  const checked = marker ? /x/i.test(context.text.slice(marker.from, marker.to)) : false;
  return (
    <span key={key} className="inline-flex items-baseline gap-2">
      <input type="checkbox" checked={checked} disabled readOnly className="translate-y-px" />
      <span>{inline(node, context, marker?.to)}</span>
    </span>
  );
}

type Cell = SyntaxNode | null;

/* The cells of a row, with `null` for an empty one: the parser has no node for it, only the `|` around it. */
function cellsOf(row: SyntaxNode): Cell[] {
  const cells: Cell[] = [];
  let cell: Cell = null;
  const parts = children(row).filter((child) => child.name === "TableCell" || child.name === "TableDelimiter");
  for (const [index, part] of parts.entries()) {
    if (part.name === "TableCell") cell = part;
    // The first `|` may be the edge of the table.
    else if (index > 0) {
      cells.push(cell);
      cell = null;
    }
  }
  if (cell !== null) cells.push(cell);
  return cells;
}

const ALIGNMENTS = { ":-": "left", "-:": "right", "::": "center" } as const;

function table(node: SyntaxNode, outer: Context, key: number): React.ReactNode {
  const context = { ...outer, table: true };
  const header = node.getChild("TableHeader");
  const columns = header ? cellsOf(header) : [];
  const delimiters = node.getChild("TableDelimiter");
  const alignments = (delimiters ? context.text.slice(delimiters.from, delimiters.to) : "")
    .split("|")
    .map((part) => part.trim())
    .filter(Boolean)
    .map((part) => ALIGNMENTS[(part[0] + part.slice(-1)) as keyof typeof ALIGNMENTS]);
  // Each row has as many cells as the header.
  const row = (cells: Cell[], Cell: "th" | "td") =>
    (fits(context, (columns.length - cells.length) * EMPTY_CELL) ? columns : columns.slice(0, cells.length)).map((_, index) => (
      <Cell key={index} align={alignments[index]}>
        {cells[index] && inline(cells[index], context)}
      </Cell>
    ));
  return (
    <TypographyTable key={key}>
      <thead>
        <tr>{row(columns, "th")}</tr>
      </thead>
      <tbody>
        {node.getChildren("TableRow").map((child, index) => (
          <tr key={index}>{row(cellsOf(child), "td")}</tr>
        ))}
      </tbody>
    </TypographyTable>
  );
}

/* The inline content of `node` from `start`: its text and its inline children in order, with
 * the whitespace at both ends trimmed. */
function inline(node: SyntaxNode, context: Context, start = node.from): React.ReactNode[] {
  const output = inlineRange(node, context, start, node.to);
  const [first] = output;
  if (typeof first === "string") output[0] = first.replace(/^[ \t\n]+/, "");
  const last = output.at(-1);
  if (typeof last === "string") output[output.length - 1] = trimEnd(last);
  return output;
}

/* `text` without the white space at its end. No pattern, as one takes quadratic time on much space inside. */
function trimEnd(text: string): string {
  let end = text.length;
  while (end > 0 && " \t\n".includes(text[end - 1])) end--;
  return text.slice(0, end);
}

function inlineRange(node: SyntaxNode, context: Context, from: number, to: number): React.ReactNode[] {
  const output: React.ReactNode[] = [];
  let at = from;
  for (const child of children(node)) {
    if (child.from < from || child.to > to) continue;
    if (child.from > at) output.push(context.text.slice(at, child.from));
    at = child.to;
    if (MARKS.has(child.name)) continue;
    output.push(inlineNode(child, context, output.length));
  }
  if (at < to) output.push(context.text.slice(at, to));
  return output;
}

function inlineNode(node: SyntaxNode, context: Context, key: number): React.ReactNode {
  const source = context.text.slice(node.from, node.to);
  switch (node.name) {
    case "Emphasis":
      return <em key={key}>{inline(node, context)}</em>;
    case "StrongEmphasis":
      return (
        <strong key={key} className="font-bold">
          {inline(node, context)}
        </strong>
      );
    case "Strikethrough":
      return <del key={key}>{inline(node, context)}</del>;
    case "InlineCode": {
      const code = codeSpan(sourceOf(context.text, node));
      return <TypographyInlineCode key={key}>{context.table ? code.replaceAll("\\|", "|") : code}</TypographyInlineCode>;
    }
    case "Link":
      return link(node, context, key);
    case "Image":
      return image(node, context, key);
    case "Autolink":
    case "URL": {
      const raw = source.replace(/^<|>$/g, "");
      const href = context.linked ? null : autolink(raw);
      return href ? (
        <TypographyLink key={key} href={href}>
          {raw}
        </TypographyLink>
      ) : (
        raw
      );
    }
    case "HardBreak":
      return <br key={key} />;
    case "Escape":
      return source.slice(1);
    case "Entity":
      return decodeEntity(source);
    case "HTMLTag":
    case "Comment":
      return source.startsWith("<!--") ? null : source;
    default:
      return <React.Fragment key={key}>{inline(node, context)}</React.Fragment>;
  }
}

/* The text of the code span `source`. */
function codeSpan(source: string): string {
  const marks = /^`+/.exec(source)?.[0].length ?? 0;
  const code = source.slice(marks, -marks).replaceAll("\n", " ");
  return code.startsWith(" ") && code.endsWith(" ") && /[^ ]/.test(code) ? code.slice(1, -1) : code;
}

/* The label of a link is the text between its first two marks. */
function link(node: SyntaxNode, context: Context, key: number): React.ReactNode {
  const marks = children(node).filter((child) => child.name === "LinkMark");
  const found = targetOf(node, context, context.resolveLink);
  if (found === undefined) return sourceOf(context.text, node);
  const label = inlineRange(node, { ...context, linked: true }, marks[0]?.to ?? node.from, marks[1]?.from ?? node.to);
  if (!found) return <React.Fragment key={key}>{label}</React.Fragment>;
  if (typeof found !== "string") return missingLink(found, label, key);
  const { anchorPrefix } = context;
  const anchor = anchorPrefix !== undefined && found.length > 1 && found.startsWith("#");
  return (
    <TypographyLink key={key} href={anchor ? `#${anchorPrefix}${found.slice(1)}` : found} title={context.links.get(node.from)?.title ?? undefined}>
      {label}
    </TypographyLink>
  );
}

function missingLink({ href }: MissingLink, label: React.ReactNode[], key: number): React.ReactNode {
  const className = "rounded-[2px] text-destructive underline decoration-dashed underline-offset-4 focus-ring";
  const title = "This link leads nowhere";
  const content = (
    <>
      {label}
      <span className="sr-only"> (broken link)</span>
    </>
  );
  return href === null ? (
    <span key={key} title={title} className={className}>
      {content}
    </span>
  ) : (
    <a key={key} href={href} title={title} className={className}>
      {content}
    </a>
  );
}

function image(node: SyntaxNode, context: Context, key: number): React.ReactNode {
  const src = targetOf(node, context, context.resolveImage);
  if (src === undefined) return sourceOf(context.text, node);
  const alt = plainText(node, context.text);
  if (!src) return alt;
  return <img key={key} src={src} alt={alt} title={context.links.get(node.from)?.title ?? undefined} loading="lazy" className="inline max-w-full" />;
}
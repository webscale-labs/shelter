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
import { MARKS, type MarkdownDocument, readMarkdown } from "@/lib/markdown";

/**
 * Renders Markdown (CommonMark with GitHub's tables, task lists, strikethrough and autolinks)
 * as React elements. Raw HTML is never rendered as HTML: HTML blocks and tags show as text and
 * HTML comments are left out, so a document can't run script or restyle the page. A text that
 * `readMarkdown` refuses shows as it is, with a line that says why.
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
  const { text: source, tree } = typeof text === "string" ? readMarkdown(text) : text;
  if (tree === null) return <PlainText text={source} />;
  const context: Context = { text: source, resolveLink, resolveImage, anchorPrefix, anchors: new Map() };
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
export function relativeTargets({ text, tree }: MarkdownDocument): string[] {
  const targets = new Set<string>();
  tree?.iterate({
    enter: ({ name, node }) => {
      if (name !== "Link" && name !== "Image") return;
      const target = node.getChild("URL");
      if (target === null) return;
      const value = urlText(text.slice(target.from, target.to));
      if (isRelative(value)) targets.add(value);
    },
  });
  return [...targets];
}

/** Whether a document starts with a heading of level 1. */
export function hasTitle({ tree }: MarkdownDocument): boolean {
  let first = tree?.topNode.firstChild;
  while (first?.name === "CommentBlock") first = first.nextSibling;
  return first?.name === "ATXHeading1" || first?.name === "SetextHeading1";
}

type Context = {
  text: string;
  resolveLink: (url: string) => LinkTarget;
  resolveImage: (url: string) => string | null;
  anchorPrefix: string | undefined;
  /** How often each heading ID was used so far. */
  anchors: Map<string, number>;
};

const ABSOLUTE = /^(https?:|mailto:)/i;
const SCHEME = /^[a-z][a-z0-9+.-]*:/i;

function urlText(raw: string): string {
  return raw.trim().replace(/^<|>$/g, "");
}

/** Whether `value` is relative to the document. `//host` is protocol-relative. */
function isRelative(value: string): boolean {
  return !value.startsWith("#") && !SCHEME.test(value) && !value.startsWith("//");
}

function url<T>(raw: string, resolve: (url: string) => T): T | string | null {
  const value = urlText(raw);
  if (value.startsWith("#") || ABSOLUTE.test(value)) return value;
  // Any other scheme (javascript:, data:, file:) is refused, and so is another host.
  return isRelative(value) ? resolve(value) : null;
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
      return <TypographyList key={key}>{blocks(node, context)}</TypographyList>;
    case "OrderedList": {
      const start = Number.parseInt(context.text.slice(node.from, node.to), 10);
      return (
        <ol
          key={key}
          start={Number.isFinite(start) && start !== 1 ? start : undefined}
          className="my-4 ms-6 list-decimal text-body text-foreground marker:text-muted-foreground [&>li]:mt-2 [&>li]:ps-1"
        >
          {blocks(node, context)}
        </ol>
      );
    }
    case "ListItem":
      return <li key={key}>{listItem(node, context)}</li>;
    case "FencedCode":
    case "CodeBlock": {
      const code = children(node)
        .filter((child) => child.name === "CodeText")
        .map((child) => context.text.slice(child.from, child.to))
        .join("\n");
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
      const html = context.text.slice(node.from, node.to);
      if (name === "CommentBlock" || /^\s*<!--/.test(html)) return null;
      return (
        <TypographyP key={key} className="whitespace-pre-wrap font-mono text-label text-muted-foreground">
          {html}
        </TypographyP>
      );
    }
    case "LinkReference":
    case "ProcessingInstructionBlock":
      return null;
    default:
      return <TypographyP key={key}>{inline(node, context)}</TypographyP>;
  }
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

/* A list item's marker is left to the list; a tight item's paragraph renders inline. */
function listItem(node: SyntaxNode, context: Context): React.ReactNode[] {
  const parts = children(node).filter((child) => child.name !== "ListMark");
  return parts.map((child, index) => {
    if (child.name === "Task") return task(child, context, index);
    if (child.name === "Paragraph" && parts.length === 1) {
      return <React.Fragment key={index}>{inline(child, context)}</React.Fragment>;
    }
    return block(child, context, index);
  });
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

function table(node: SyntaxNode, context: Context, key: number): React.ReactNode {
  const [header, ...body] = children(node)
    .filter((child) => child.name === "TableHeader" || child.name === "TableRow")
    .map((row) => children(row).filter((child) => child.name === "TableCell"));
  return (
    <TypographyTable key={key}>
      {header && (
        <thead>
          <tr>
            {header.map((cell, index) => (
              <th key={index}>{inline(cell, context)}</th>
            ))}
          </tr>
        </thead>
      )}
      <tbody>
        {body.map((row, rowIndex) => (
          <tr key={rowIndex}>
            {row.map((cell, index) => (
              <td key={index}>{inline(cell, context)}</td>
            ))}
          </tr>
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
  if (typeof first === "string") output[0] = first.trimStart();
  const last = output.at(-1);
  if (typeof last === "string") output[output.length - 1] = last.trimEnd();
  return output;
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
      const marks = children(node).filter((child) => child.name === "CodeMark");
      const code = context.text.slice(marks[0]?.to ?? node.from, marks[1]?.from ?? node.to);
      return <TypographyInlineCode key={key}>{code.trim()}</TypographyInlineCode>;
    }
    case "Link":
      return link(node, context, key);
    case "Image":
      return image(node, context, key);
    case "Autolink":
    case "URL": {
      const raw = source.replace(/^<|>$/g, "");
      const href = autolink(raw);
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

/* `[label](url "title")`: the label is the text between the first two link marks. */
function link(node: SyntaxNode, context: Context, key: number): React.ReactNode {
  const marks = children(node).filter((child) => child.name === "LinkMark");
  const target = node.getChild("URL");
  const label = inlineRange(node, context, marks[0]?.to ?? node.from, marks[1]?.from ?? node.to);
  const found = target ? url(context.text.slice(target.from, target.to), context.resolveLink) : null;
  if (!found) return <React.Fragment key={key}>{label}</React.Fragment>;
  if (typeof found !== "string") return missingLink(found, label, key);
  const { anchorPrefix } = context;
  const anchor = anchorPrefix !== undefined && found.length > 1 && found.startsWith("#");
  return (
    <TypographyLink key={key} href={anchor ? `#${anchorPrefix}${found.slice(1)}` : found}>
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
  const marks = children(node).filter((child) => child.name === "LinkMark");
  const target = node.getChild("URL");
  const alt = context.text.slice(marks[0]?.to ?? node.from, marks[1]?.from ?? node.to);
  const src = target ? url(context.text.slice(target.from, target.to), context.resolveImage) : null;
  if (!src) return alt;
  return <img key={key} src={src} alt={alt} loading="lazy" className="inline max-w-full" />;
}

const NAMED_ENTITIES = new Map([
  ["amp", "&"],
  ["lt", "<"],
  ["gt", ">"],
  ["quot", '"'],
  ["apos", "'"],
  ["nbsp", "\u00a0"],
  ["copy", "©"],
  ["reg", "®"],
  ["trade", "™"],
  ["hellip", "…"],
  ["mdash", "—"],
  ["ndash", "–"],
]);

function decodeEntity(entity: string): string {
  const body = entity.slice(1, -1);
  if (body.startsWith("#")) {
    const hex = body[1] === "x" || body[1] === "X";
    const code = Number.parseInt(body.slice(hex ? 2 : 1), hex ? 16 : 10);
    return Number.isFinite(code) && code > 0 && code <= 0x10ffff ? String.fromCodePoint(code) : entity;
  }
  return NAMED_ENTITIES.get(body) ?? entity;
}

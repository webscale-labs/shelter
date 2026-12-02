import * as React from "react";
import { GFM, parser } from "@lezer/markdown";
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

/**
 * Renders Markdown (CommonMark with GitHub's tables, task lists, strikethrough and autolinks)
 * as React elements. Raw HTML is never rendered as HTML: HTML blocks and tags show as text and
 * HTML comments are left out, so a document can't run script or restyle the page.
 *
 * `resolveLink` and `resolveImage` turn a relative URL of the document into one the page can
 * use; they give `null` for a URL that must not be followed. Absolute `http`, `https` and
 * `mailto` URLs and `#` anchors are kept as they are.
 */
export function Markdown({
  text,
  resolveLink,
  resolveImage,
}: {
  text: string;
  resolveLink: (url: string) => string | null;
  resolveImage: (url: string) => string | null;
}) {
  const tree = markdownParser.parse(text);
  const context: Context = { text, resolveLink, resolveImage };
  return <div className="min-w-0 break-words">{blocks(tree.topNode, context)}</div>;
}

const markdownParser = parser.configure(GFM);

type Context = {
  text: string;
  resolveLink: (url: string) => string | null;
  resolveImage: (url: string) => string | null;
};

const ABSOLUTE = /^(https?:|mailto:)/i;
const SCHEME = /^[a-z][a-z0-9+.-]*:/i;

function url(raw: string, resolve: (url: string) => string | null): string | null {
  const value = raw.trim().replace(/^<|>$/g, "");
  if (value.startsWith("#") || ABSOLUTE.test(value)) return value;
  // Any other scheme (javascript:, data:, file:) is refused; `//host` is protocol-relative.
  if (SCHEME.test(value) || value.startsWith("//")) return null;
  return resolve(value);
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
  return children(node).map((child, index) => block(child, context, index));
}

const HEADINGS = [TypographyH1, TypographyH2, TypographyH3, TypographyH4, TypographyH4, TypographyH4];

function block(node: SyntaxNode, context: Context, key: number): React.ReactNode {
  const name = node.name;
  const heading = /^(?:ATX|Setext)Heading(\d)$/.exec(name);
  if (heading) {
    const Heading = HEADINGS[Number(heading[1]) - 1];
    return (
      <Heading key={key} className="mt-6 first:mt-0">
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

/* Syntax that only marks up its neighbours and never shows. */
const MARKS = new Set([
  "HeaderMark",
  "EmphasisMark",
  "CodeMark",
  "LinkMark",
  "QuoteMark",
  "StrikethroughMark",
  "TableDelimiter",
  "ListMark",
  "TaskMarker",
]);

/* The inline content of `node` from `start`: its text and its inline children in order, with
 * the whitespace at both ends trimmed. */
function inline(node: SyntaxNode, context: Context, start = node.from): React.ReactNode[] {
  const output = inlineRange(node, context, start, node.to);
  if (typeof output[0] === "string") output[0] = output[0].replace(/^\s+/, "");
  const last = output.length - 1;
  if (typeof output[last] === "string") output[last] = (output[last] as string).replace(/\s+$/, "");
  return output;
}

/* The inline content of `node` between `from` and `to`. */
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
  const href = target ? url(context.text.slice(target.from, target.to), context.resolveLink) : null;
  if (!href) return <React.Fragment key={key}>{label}</React.Fragment>;
  return (
    <TypographyLink key={key} href={href}>
      {label}
    </TypographyLink>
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

const NAMED_ENTITIES: Record<string, string> = {
  amp: "&",
  lt: "<",
  gt: ">",
  quot: '"',
  apos: "'",
  nbsp: "\u00a0",
  copy: "©",
  reg: "®",
  trade: "™",
  hellip: "…",
  mdash: "—",
  ndash: "–",
};

function decodeEntity(entity: string): string {
  const body = entity.slice(1, -1);
  if (body.startsWith("#")) {
    const hex = body[1] === "x" || body[1] === "X";
    const code = Number.parseInt(body.slice(hex ? 2 : 1), hex ? 16 : 10);
    return Number.isFinite(code) && code > 0 && code <= 0x10ffff ? String.fromCodePoint(code) : entity;
  }
  return NAMED_ENTITIES[body] ?? entity;
}

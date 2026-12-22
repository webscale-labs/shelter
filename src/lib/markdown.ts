import type { Tree } from "@lezer/common";
import {
  type BlockContext,
  type Element,
  GFM,
  type InlineContext,
  type LeafBlock,
  type Line,
  type MarkdownConfig,
  parser,
} from "@lezer/markdown";

/**
 * A Markdown text and its syntax tree. `tree` is `null` for a text that would take too long to
 * show: such a text shows as it is.
 *
 * The parser takes quadratic time on some texts, and every page of the server waits while one is
 * rendered. So it works within a budget of steps that grows with the length of the text. Only the
 * text decides how many steps it takes, never the time, so the server and the browser agree on
 * which texts show as they are.
 */
export type MarkdownDocument = { text: string; tree: Tree | null };

/** The steps that every text may take, and those for each character. One takes about a nanosecond. */
const BASE_STEPS = 1_000_000;
const STEPS_PER_CHARACTER = 100;

/** The deepest nesting of blocks in each other, and of inline markup. The parser and React recurse. */
const MAX_DEPTH = 100;

/** The most nodes that show. A page of so many takes most of a second, and has several MB. */
const MAX_NODES = 100_000;

/** The steps for one line in one block around it. */
const LINE_STEPS = 8;

/** The steps for one character of a web address, which several patterns are tried on, and again for each part of its end. */
const URL_STEPS = 24;
const URL_END_STEPS = 4;

/** The steps for one character of what may be a link definition, which is also copied. */
const DEFINITION_STEPS = 4;

/** The longest paragraph in a quote that an editor takes as one. */
const MAX_QUOTED = 4_000;

/** The nodes that only mark up their neighbours and never show. */
export const MARKS = new Set([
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

export function readMarkdown(text: string): MarkdownDocument {
  work = new Work(text);
  try {
    const tree = markdownParser.parse(text);
    let nodes = 0;
    tree.iterate({
      enter: ({ name }) => {
        if (!MARKS.has(name)) nodes++;
      },
    });
    return { text, tree: nodes > MAX_NODES ? null : tree };
  } catch (error) {
    if (error instanceof TooMuchWork) return { text, tree: null };
    throw error;
  }
}

class TooMuchWork extends Error {}

/** An element as the parser has it. Its types leave the children out. */
type Nested = Element & { children: readonly Nested[] };

/** What the parser has done of one text. */
class Work {
  private left: number;
  private readonly lines: number;
  private blocks = 0;
  private depth = 0;
  /** The paragraph that is being read, whether it may define a link, and the quote marks in it. */
  private leaf: LeafBlock | null = null;
  private definition = false;
  private marks = 0;
  /** Of the inline text that is being parsed: the last position, and what was tried there in vain. */
  private at = 0;
  private tried = 0;
  /** At most how many elements and delimiters the parser keeps of it. */
  parts = 0;

  constructor(text: string) {
    this.left = BASE_STEPS + STEPS_PER_CHARACTER * text.length;
    let lines = 1;
    for (let at = text.indexOf("\n"); at >= 0; at = text.indexOf("\n", at + 1)) lines++;
    this.lines = lines;
  }

  spend(steps: number) {
    this.left -= steps;
    if (this.left < 0) throw new TooMuchWork();
  }

  /** Another block starts in `depth` others. Each further line may pass through all of them. */
  startBlock(depth: number, line: string) {
    // Each block is a node, so a text with too many of them needn't be read to its end.
    if (depth > MAX_DEPTH || ++this.blocks > MAX_NODES) throw new TooMuchWork();
    if (depth > this.depth) {
      this.spend((depth - this.depth) * this.lines * LINE_STEPS);
      this.depth = depth;
    }
    this.spend(line.length);
  }

  startLeaf(leaf: LeafBlock) {
    this.leaf = leaf;
    this.definition = leaf.content.startsWith("[");
    this.marks = 0;
  }

  addLine(marks: number) {
    this.marks += marks;
    // A link definition is read again with each line.
    if (this.leaf && this.definition) this.spend(DEFINITION_STEPS * this.leaf.content.length);
  }

  /** The marks are put between the rows of a table one by one. */
  finishLeaf() {
    this.spend(this.marks * this.marks);
  }

  startInline(at: number) {
    this.at = at - 1;
    this.tried = 0;
    this.parts = 0;
  }

  /** The parser is at `at`. It has passed one character without an element, or a longer element. */
  step(at: number) {
    this.spend(1);
    if (at === this.at + 1) this.spend(this.tried);
    else this.parts++;
    this.at = at;
    this.tried = 0;
  }

  /** The characters before `end` are no elements. */
  skip(end: number) {
    this.at = end - 1;
  }

  try(steps: number) {
    this.tried = steps;
  }

  finishInline(text: string, offset: number, elements: readonly Element[]) {
    this.spend(this.tried);
    // The quote marks of a paragraph are put between its elements one by one.
    const { leaf, marks } = this;
    if (marks > 0 && leaf?.start === offset && text.length + 3 >= leaf.content.length) this.spend(marks * (marks + this.parts));
    let level = elements as readonly Nested[];
    for (let depth = 0; level.length > 0; depth++) {
      if (depth > MAX_DEPTH) throw new TooMuchWork();
      level = level.flatMap((element) => element.children);
    }
  }
}

/** Of the text that is being parsed now. */
let work = new Work("");

/**
 * Counts what the other parsers do. They come after it, at each block and at each character of an
 * inline text that isn't part of an element yet.
 */
const counting: MarkdownConfig = {
  parseBlock: [
    {
      name: "Work",
      before: "LinkReference",
      parse(cx, line) {
        work.startBlock(cx.depth, line.text);
        return false;
      },
      leaf(_, leaf) {
        work.startLeaf(leaf);
        return {
          nextLine(_, line) {
            work.addLine(line.markers.length);
            return false;
          },
          finish() {
            work.finishLeaf();
            return false;
          },
        };
      },
      endLeaf(cx, line) {
        const indent = indentBelow(cx, line);
        work.spend(indent * indent);
        return false;
      },
    },
  ],
  parseInline: [{ name: "Work", before: "Escape", parse: countInline }],
};

/**
 * For an editor, whose text can't show without its parser: what would take too long there gets no
 * markup, and the rest of the text keeps its own. Each paragraph has a budget.
 */
export const editorLimits: MarkdownConfig = {
  parseBlock: [
    {
      name: "Limits",
      before: "LinkReference",
      parse(cx, line) {
        if (cx.depth <= MAX_DEPTH) return false;
        const from = cx.lineStart + line.pos;
        cx.nextLine();
        cx.addElement(cx.elt("Paragraph", from, cx.prevLineEnd()));
        return true;
      },
      leaf(_, leaf) {
        if (!leaf.content.startsWith("[")) return null;
        let steps = 0;
        return {
          nextLine() {
            steps += DEFINITION_STEPS * leaf.content.length;
            // Without the parser of link definitions, and of what else the paragraph could become.
            if (steps > BASE_STEPS) leaf.parsers = [];
            return false;
          },
          finish: () => false,
        };
      },
      // A quoted paragraph takes the more time for each of its quote marks, the longer it is.
      endLeaf: (cx, line, leaf) =>
        indentBelow(cx, line) ** 2 > BASE_STEPS || (line.markers.length > 0 && leaf.content.length > MAX_QUOTED),
    },
  ],
  parseInline: [
    {
      name: "Limits",
      before: "Escape",
      parse(cx, next, at) {
        if (at === cx.offset) work = new Work(cx.slice(at, cx.end));
        try {
          return countInline(cx, next, at);
        } catch (error) {
          if (error instanceof TooMuchWork) return cx.end;
          throw error;
        }
      },
    },
  ],
};

/**
 * The length of the space before the next line, if a table can start here. The test for that tries
 * every way to split the space.
 */
function indentBelow(cx: BlockContext, line: Line): number {
  return line.text.includes("|") ? (/^[>\s]*/.exec(cx.peekLine())?.[0].length ?? 0) : 0;
}

function countInline(cx: InlineContext, next: number, at: number): number {
  if (at === cx.offset) work.startInline(at);
  work.step(at);
  switch (String.fromCharCode(next)) {
    case " ": {
      // Only spaces before a line break mean something. The parser would look for it at each one.
      const end = endOfRun(cx, next, at);
      if (cx.slice(end, end + 1) === "\n") return -1;
      work.skip(end);
      return end;
    }
    case "`":
      if (cx.char(at - 1) !== next) work.try(cx.end - at);
      return -1;
    case "<":
      work.try(cx.end - at);
      return -1;
    case "*":
    case "_":
    case "~": {
      // Each of these can end an emphasis, whose start is looked for in all parts.
      const length = endOfRun(cx, next, at) - at;
      work.parts += length;
      work.spend(length * work.parts);
      return -1;
    }
    case "]":
      work.spend(work.parts);
      if (cx.slice(at + 1, at + 2) === "(") work.try(cx.end - at);
      return -1;
    case "[":
      work.parts++;
      return -1;
    case "h":
    case "w":
      if (/^(?:https?:\/\/|www\.)/.test(cx.slice(at, at + 8))) spendOnUrl(cx, at);
      return -1;
    default:
      return -1;
  }
}

/** The end of the characters `char` from `start` on. */
function endOfRun(cx: InlineContext, char: number, start: number): number {
  let end = start + 1;
  while (cx.char(end) === char) end++;
  return end;
}

/**
 * The parser reads each two neighbouring labels of the host again from each character of the first
 * one, and the whole address again for each bracket and entity that it takes off the end.
 */
function spendOnUrl(cx: InlineContext, start: number) {
  const [url, host] = /^(?:https?:\/\/)?([\w.-]*)[^\s<]*/.exec(cx.slice(start, cx.end)) ?? ["", ""];
  let label = 0;
  let longest = 0;
  for (const char of host) {
    label = char === "." ? 0 : label + 1;
    if (label > longest) longest = label;
  }
  let ends = 0;
  for (let end = url.length; end > 0 && /[?!.,:*_~);]/.test(url[end - 1]); end--) {
    if (url[end - 1] === ")") ends++;
    if (url[end - 1] !== ";") continue;
    ends++;
    while (/[\w#]/.test(url.charAt(end - 2))) end--;
    if (url.charAt(end - 2) !== "&") break;
    end--;
  }
  work.spend(work.parts + (URL_STEPS + URL_END_STEPS * ends) * url.length + longest * longest);
}

/** A line `---` right below a table is a rule, as on GitHub. The parser would make a heading of the table. */
const ruleBelowTable: MarkdownConfig = {
  parseBlock: [
    {
      name: "RuleBelowTable",
      endLeaf: (_, line, leaf) =>
        /^-{3,}[ \t]*$/.test(line.text.slice(line.pos)) && leaf.parsers.some((parser) => "rows" in parser && parser.rows),
    },
  ],
};

const markdownParser = parser.configure([counting, ruleBelowTable, GFM]);

const parseInline = markdownParser.parseInline;
markdownParser.parseInline = function (text, offset) {
  if (text === "") return [];
  const elements = parseInline.call(this, text, offset);
  work.finishInline(text, offset, elements);
  return elements;
};

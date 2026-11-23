import type { ThemeRegistration } from "shiki"

/*
 * Dogwoman's syntax theme for Shiki. Every color is a token from dogwoman.css rather than a hex
 * value, so one theme serves light and dark: switching data-theme recolors highlighted code and
 * fades it with the rest of the page, with no re-highlighting. The --syntax-* tokens hold 4.5:1 on
 * the card and on every diff background in both themes.
 *
 * Plain TypeScript with no imports beyond types, so a Node renderer can load it as well as the
 * browser.
 */
export const DOGWOMAN_SHIKI_THEME_NAME = "dogwoman"

export const dogwomanShikiTheme: ThemeRegistration = {
  name: DOGWOMAN_SHIKI_THEME_NAME,
  type: "light",
  colors: {
    "editor.background": "var(--card)",
    "editor.foreground": "var(--foreground)",
    "terminal.ansiGreen": "var(--success)",
    "terminal.ansiRed": "var(--destructive)",
    "terminal.ansiBlue": "var(--accent)",
  },
  tokenColors: [
    {
      scope: ["comment", "punctuation.definition.comment", "string.comment"],
      settings: { foreground: "var(--syntax-comment)", fontStyle: "italic" },
    },
    {
      scope: ["keyword", "keyword.control", "keyword.operator.new", "storage", "storage.type", "storage.modifier"],
      settings: { foreground: "var(--syntax-keyword)" },
    },
    {
      scope: ["keyword.operator", "punctuation", "meta.brace", "punctuation.separator", "punctuation.terminator"],
      settings: { foreground: "var(--syntax-punctuation)" },
    },
    {
      scope: ["string", "string.quoted", "string.template", "string.regexp", "markup.inline.raw", "markup.fenced_code"],
      settings: { foreground: "var(--syntax-string)" },
    },
    {
      scope: [
        "constant",
        "constant.numeric",
        "constant.language",
        "constant.character",
        "constant.other",
        "variable.other.constant",
        "support.constant",
        "string.escape",
        "constant.character.escape",
      ],
      settings: { foreground: "var(--syntax-constant)" },
    },
    {
      scope: ["entity.name.function", "support.function", "meta.function-call", "entity.name.macro", "support.macro"],
      settings: { foreground: "var(--syntax-function)" },
    },
    {
      scope: [
        "entity.name.type",
        "entity.name.class",
        "entity.name.struct",
        "entity.name.enum",
        "entity.name.trait",
        "entity.name.namespace",
        "entity.other.inherited-class",
        "support.type",
        "support.class",
        "storage.type.primitive",
      ],
      settings: { foreground: "var(--syntax-type)" },
    },
    {
      scope: ["entity.name.tag", "support.class.component"],
      settings: { foreground: "var(--syntax-keyword)" },
    },
    {
      scope: ["entity.other.attribute-name", "variable.parameter", "meta.attribute", "entity.name.lifetime", "storage.modifier.lifetime"],
      settings: { foreground: "var(--syntax-type)" },
    },
    {
      scope: ["variable", "variable.other", "meta.definition.variable"],
      settings: { foreground: "var(--foreground)" },
    },
    { scope: ["markup.heading", "entity.name.section"], settings: { foreground: "var(--syntax-function)", fontStyle: "bold" } },
    { scope: ["markup.bold"], settings: { fontStyle: "bold" } },
    { scope: ["markup.italic"], settings: { fontStyle: "italic" } },
    { scope: ["markup.underline.link", "string.other.link"], settings: { foreground: "var(--syntax-keyword)" } },
    { scope: ["markup.inserted"], settings: { foreground: "var(--syntax-string)" } },
    { scope: ["markup.deleted"], settings: { foreground: "var(--syntax-constant)" } },
    { scope: ["invalid"], settings: { foreground: "var(--destructive)" } },
  ],
}

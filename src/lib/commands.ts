/**
 * Quoting for the commands and configuration lines that a page offers to copy. Names in them come
 * from repositories, so they can hold anything: every such name goes through one of these.
 */

/** What a terminal may act on when it is pasted, or what changes how the text around it looks. */
const CONTROL = /[\p{Cc}\p{Cf}\p{Zl}\p{Zp}]/u;

/**
 * `word` as one word of a command, for POSIX shells and fish. fish takes `\'` and `\\` as escapes
 * inside single quotes, so a backslash stands outside of them. Control characters are written as
 * escapes, because a terminal would act on them during a paste.
 */
export function shellWord(word: string): string {
  if (/^[\w@+:,./-][\w@%+=:,./-]*$/.test(word)) return word;
  if (!CONTROL.test(word)) return `'${word.replace(/['\\]/g, (char) => `'\\${char}'`)}'`;
  // No quote or backslash of the word stays, so a shell without `$'…'` still reads one word.
  const escaped = Array.from(new TextEncoder().encode(word), (byte) => {
    const char = String.fromCharCode(byte);
    return /[\w@%+=:,./ -]/.test(char) ? char : `\\${byte.toString(8).padStart(3, "0")}`;
  });
  return `$'${escaped.join("")}'`;
}

/** The relative path `path` as a word that no program takes for an option, or vim for a `+command`. */
export function shellPath(path: string): string {
  return shellWord(/^[-+]/.test(path) ? `./${path}` : path);
}

/** A string of the Nix language, or `null` for a control character, which Nix has no escape for. */
export function nixString(text: string): string | null {
  const escaped = text
    .replace(/["\\]|\$(?=\{)/g, "\\$&")
    .replaceAll("\n", "\\n")
    .replaceAll("\r", "\\r")
    .replaceAll("\t", "\\t");
  return CONTROL.test(escaped) ? null : `"${escaped}"`;
}

const NIX_KEYWORDS = new Set(["assert", "else", "if", "in", "inherit", "let", "or", "rec", "then", "with"]);

/** An attribute path of the Nix language, such as `inputs."my.flake".url`, or `null` as `nixString`. */
export function nixAttrPath(names: readonly string[]): string | null {
  const parts = names.map((name) =>
    /^[A-Za-z_][\w'-]*$/.test(name) && !NIX_KEYWORDS.has(name) ? name : nixString(name),
  );
  return parts.includes(null) ? null : parts.join(".");
}

/** `text` in the fragment of a flake reference, which Nix percent-decodes before it reads it. */
function encodeFragment(text: string): string {
  return encodeURIComponent(text).replaceAll("%40", "@");
}

/**
 * The installable `ref#names`, as `nix build` takes it (still to be quoted for the shell), or `null`
 * for a name that its attribute paths can't have: they know quotes, but no escapes.
 */
function flakeInstallable(ref: string, names: readonly string[]): string | null {
  if (names.some((name) => name === "" || name.includes('"'))) return null;
  const parts = names.map((name) => (/^[\w@-]+$/.test(name) ? name : `"${encodeFragment(name)}"`));
  return `${ref}#${parts.join(".")}`;
}

/** A flake output, by its kind (`packages`, `deploy.nodes`, …), its system if it has one, and its name. */
export type OutputName = { kind: string; system: string; name: string };

/**
 * The command that builds or uses the output of the flake `ref`, or `null` for a kind without one,
 * and for a name that its program can't be given. Each program reads names in its own way.
 */
export function outputCommand(ref: string, { kind, system, name }: OutputName): string | null {
  switch (kind) {
    case "packages":
      return name === "default" ? `nix build ${shellWord(ref)}` : nixCommand("nix build", ref, [name], [kind, system, name]);
    case "checks":
      return nixCommand("nix build", ref, [kind, system, name], [kind, system, name]);
    case "devShells":
      return nixCommand("nix develop", ref, [name], [kind, system, name]);
    case "apps":
      // `nix run --expr` takes only a derivation.
      return nixCommand("nix run", ref, [name], null);
    case "templates":
      return nixCommand("nix flake init -t", ref, [name], null);
    case "nixosConfigurations":
      // It puts the name in quotes itself, and passes it to Nix as it is.
      if (name === "" || name.includes('"')) return null;
      return `nixos-rebuild build --flake ${shellWord(`${ref}#${encodeFragment(name)}`)}`;
    case "homeConfigurations":
      // It escapes the name for Nix itself.
      if (name === "" || /["#]/.test(name)) return null;
      return `home-manager build --flake ${shellWord(`${ref}#${name}`)}`;
    case "deploy.nodes": {
      // deploy-rs knows neither escape, and takes a quoted name only with a profile after it, or none after the dot.
      const node = nixAttrPath([name]);
      if (name === "" || node === null || node.includes("\\")) return null;
      return `deploy ${shellWord(`${ref}#${node}${node.startsWith('"') ? "." : ""}`)}`;
    }
    default:
      return null;
  }
}

/** `command` on `ref#names`, or else on the attribute `path` as an expression, which can have any name. */
function nixCommand(command: string, ref: string, names: string[], path: string[] | null): string | null {
  const installable = flakeInstallable(ref, names);
  if (installable !== null) return `${command} ${shellWord(installable)}`;
  const flake = nixString(ref);
  const attr = path && nixAttrPath(path);
  return flake === null || attr === null ? null : `${command} --expr ${shellWord(`(builtins.getFlake ${flake}).${attr}`)}`;
}

/** A TOML string. */
export function tomlString(text: string): string {
  return JSON.stringify(text).replace(/[\p{Cc}\p{Cf}]/gu, (char) => {
    const code = char.codePointAt(0) ?? 0;
    return code > 0xffff ? `\\U${code.toString(16).padStart(8, "0")}` : `\\u${code.toString(16).padStart(4, "0")}`;
  });
}

/** One key of a TOML table header or assignment. */
export function tomlKey(name: string): string {
  return /^[A-Za-z0-9_-]+$/.test(name) ? name : tomlString(name);
}

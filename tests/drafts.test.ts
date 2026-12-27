import { expect, mock, test } from "bun:test";

// One tab: the module, with hooks that run at once, and the storage of the browser.
const react = {
  useEffect: (effect: () => void) => effect(),
  useSyncExternalStore: <T,>(_: unknown, read: () => T) => read(),
};
mock.module("react", () => ({ ...react, default: react }));

class MemoryStorage {
  setItem(name: string, value: string) {
    Object.assign(this, { [name]: value });
  }
  getItem(name: string): string | null {
    return Object.hasOwn(this, name) ? (this as unknown as Record<string, string>)[name] : null;
  }
  removeItem(name: string) {
    delete (this as unknown as Record<string, string>)[name];
  }
}

const events = new EventTarget();
const local = new MemoryStorage();
Object.assign(globalThis, { window: events, sessionStorage: new MemoryStorage(), localStorage: local });

const { forgetDrafts, keepDraft, stillSignedIn, unsavedText, useDrafts, useKeepsDrafts } = await import("@/lib/drafts");

/** What another tab writes to `localStorage`. */
function elsewhere(key: string, newValue: string) {
  local.setItem(key, newValue);
  events.dispatchEvent(Object.assign(new Event("storage"), { key, newValue }));
}

const signedIn = (user: string) => elsewhere("shelter.signed-in", JSON.stringify({ user, at: Date.now() }));
const draft = (text: string) => ({
  key: "edit",
  user: "ann",
  path: "ann/project",
  version: "trunk",
  page: "a",
  title: "A",
  base: { bookmark: "main", proposal: null, source: { commitId: "1", file: "a.md", text: "", lastChange: null } },
  text,
  message: "",
  at: Date.now(),
});

test("a tab keeps nothing after a sign-out elsewhere, says so, and goes on when its user is back", async () => {
  useDrafts("ann", null);
  expect(keepDraft(draft("one"))).toBe(true);

  elsewhere("shelter.signed-out", String(Date.now()));
  expect(await unsavedText()).toBeNull();
  expect(useKeepsDrafts()).toBe(false);
  expect(keepDraft(draft("two"))).toBe(false);

  signedIn("bob");
  expect(keepDraft(draft("two"))).toBe(false);

  signedIn("ann");
  expect(useKeepsDrafts()).toBe(true);
  expect(keepDraft(draft("two"))).toBe(true);
  expect(await unsavedText()).toBe("here");
});

test("a sign-out that failed is taken back in every tab", () => {
  forgetDrafts();
  expect(keepDraft(draft("three"))).toBe(false);
  stillSignedIn();
  expect(keepDraft(draft("three"))).toBe(true);
  expect(JSON.parse(local.getItem("shelter.signed-in") ?? "null")).toMatchObject({ user: "ann" });
});

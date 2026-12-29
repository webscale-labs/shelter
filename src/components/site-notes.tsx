/** Why a hosted site failed, with its `code`. */
export function FailureReason({ text }: { text: string }) {
  return (
    <p className="whitespace-pre-wrap wrap-anywhere">
      {text.split("`").map((part, index) => (index % 2 === 1 ? <code key={index} className="font-mono">{part}</code> : part))}
    </p>
  );
}

/** The private inputs that keep a site from everyone. `hidden` says whether there are some that the viewer can't read. */
export function ClosingInputs({ named, hidden }: { named: readonly string[]; hidden: boolean }) {
  return (
    <p className="min-w-0 wrap-anywhere">
      Contains private inputs
      {named.map((input, index) => (
        <span key={input}>
          {index === 0 ? ": " : ", "}
          {input === "source_fetch" ? "sources fetched with the project’s credentials" : <code className="font-mono">{input}</code>}
        </span>
      ))}
      {hidden && (named.length > 0 ? ", and some that you can’t read" : " that you can’t read")}
    </p>
  );
}

import { Fragment } from "react";
import type { SnippetPart } from "$/treat";

export function SearchHighlight({ parts }: { parts: SnippetPart[] }) {
  return parts.map((part, index) => part.matched
    ? <mark key={index} className="rounded-sm bg-accent text-accent-foreground">{part.text}</mark>
    : <Fragment key={index}>{part.text}</Fragment>);
}

import type { EvaluatedValue, NixOptionDefinition, NixOptionOrigins } from "$/nix_origins";
import { Badge } from "@/components/ui/badge";
import { priorityLabel } from "@/lib/flake";
import { codeHref, commitRev } from "@/lib/project-route";
import { cn } from "@/lib/utils";

/** The value of a NixOS option and each definition of it, those that make the value first. */
export function OptionOrigins({ origins }: { origins: NixOptionOrigins }) {
  const { definitions, omitted } = origins;
  // None is known to win if a priority is missing, or if the question went on below the option.
  const decided = definitions.some((definition) => definition.won);
  return (
    <>
      <Value value={origins.value} className="max-h-60" />
      <h3 className="text-caption font-bold text-foreground">Definitions</h3>
      {definitions.length === 0 ? (
        <p className="text-caption text-muted-foreground">Nothing defines this option.</p>
      ) : (
        <ul className="divide-y divide-border rounded-md border">
          {definitions.map((definition, index) => (
            <li key={index} className="flex min-w-0 flex-col gap-1.5 px-3 py-2 text-caption">
              <div className="flex min-w-0 flex-wrap items-center gap-1.5">
                {decided && (
                  <Badge tone={definition.won ? "success" : "neutral"} size="sm">
                    {definition.won ? "used" : "overridden"}
                  </Badge>
                )}
                <Badge tone="outline" size="sm" className="font-mono">
                  {definition.isDefault ? "option default" : priorityLabel(definition.priority)}
                </Badge>
                <Place definition={definition} />
              </div>
              <Value value={definition.value} className="max-h-40" />
            </li>
          ))}
        </ul>
      )}
      {omitted > 0 && <p className="text-caption text-muted-foreground">{omitted} more are not listed.</p>}
    </>
  );
}

function Place({ definition: { file, fileHidden, line } }: { definition: NixOptionDefinition }) {
  if (file === null) {
    return fileHidden && <span className="text-muted-foreground">in an input that you can’t read</span>;
  }
  const place = line === null ? file.path : `${file.path}:${line}`;
  return (
    <span className="min-w-0 font-mono text-[11px] wrap-anywhere">
      {file.input !== null && <span className="text-muted-foreground">{file.input} · </span>}
      {file.project !== null && file.commit !== null ? (
        <a
          href={`${codeHref(file.project, commitRev(file.commit), file.path)}${line === null ? "" : `#L${line}`}`}
          className="text-accent hover:underline"
        >
          {place}
        </a>
      ) : (
        <span className="text-foreground">{place}</span>
      )}
    </span>
  );
}

function Value({ value, className }: { value: EvaluatedValue; className: string }) {
  if (value.json === null) {
    return <p className="font-mono text-[11px] whitespace-pre-wrap wrap-anywhere text-destructive">{value.error}</p>;
  }
  return (
    <pre
      className={cn(
        "overflow-auto rounded-md border bg-card-muted px-2 py-1.5 font-mono text-[11px] leading-relaxed text-foreground",
        className,
      )}
    >
      {value.json}
      {value.truncated && "\n…"}
    </pre>
  );
}

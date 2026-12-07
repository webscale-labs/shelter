import { Button } from "@/components/ui/button";
import { cn } from "@/lib/utils";

/** The Previous and Next links of a paged list, each left out at its end of the list. */
export function PageLinks({ label, previous, next, className }: {
  label: string; previous: string | null; next: string | null; className?: string;
}) {
  if (previous === null && next === null) return null;
  return (
    <nav aria-label={label} className={cn("flex gap-2", className)}>
      {previous !== null && <Button size="sm" variant="secondary" render={<a href={previous} />}>Previous</Button>}
      {next !== null && <Button size="sm" variant="secondary" render={<a href={next} />}>Next</Button>}
    </nav>
  );
}

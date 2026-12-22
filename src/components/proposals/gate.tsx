/** One line of a list of merge requirements, marked by whether it is met. */
export function Gate({ pass, children }: { pass: boolean; children: React.ReactNode }) {
  return <li className="flex items-baseline gap-1.5"><span aria-hidden className={pass ? "text-success" : "text-warning"}>{pass ? "✓" : "–"}</span>{children}</li>;
}

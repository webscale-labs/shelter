import type { ReactNode } from "react";
import { Empty, EmptyContent, EmptyDescription, EmptyHeader, EmptyMedia, EmptyTitle } from "@/components/ui/empty";

/** A page section with nothing to show: a dashed card with a title, why it is empty, and what to do about it. */
export function EmptyState({ title, icon, action, children }: {
  title: ReactNode; icon?: ReactNode; action?: ReactNode; children?: ReactNode;
}) {
  return (
    <Empty className="border border-dashed border-border bg-card">
      <EmptyHeader>
        {icon && <EmptyMedia variant="icon">{icon}</EmptyMedia>}
        <EmptyTitle>{title}</EmptyTitle>
        {children && <EmptyDescription>{children}</EmptyDescription>}
      </EmptyHeader>
      {action && <EmptyContent>{action}</EmptyContent>}
    </Empty>
  );
}

/** An empty list inside a settings section: one dashed line of text. */
export function EmptyNote({ children }: { children: ReactNode }) {
  return <p className="rounded-md border border-dashed px-3 py-6 text-center text-caption text-muted-foreground">{children}</p>;
}

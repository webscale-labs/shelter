"use client";

import Folder01Icon from "@hugeicons/core-free-icons/Folder01Icon";
import { HugeiconsIcon } from "@hugeicons/react";
import { type LiveValue, useLive } from "@treatjs/live";
import type { Project } from "$/projects";
import { Badge } from "@/components/ui/badge";
import {
  Empty,
  EmptyContent,
  EmptyDescription,
  EmptyHeader,
  EmptyMedia,
  EmptyTitle,
} from "@/components/ui/empty";
import {
  Item,
  ItemActions,
  ItemContent,
  ItemDescription,
  ItemGroup,
  ItemTitle,
} from "@/components/ui/item";
import { Snippet } from "@/components/ui/snippet";

/**
 * The hosted projects. It shows the rows of the server render during hydration, then the rows of
 * the live table, so a project created or pushed elsewhere appears without a reload.
 */
export function ProjectList({ value }: { value: LiveValue<Project> }) {
  const { rows } = useLive(value);

  if (rows.length === 0) {
    return (
      <Empty className="border border-dashed border-border bg-card">
        <EmptyHeader>
          <EmptyMedia variant="icon">
            <HugeiconsIcon icon={Folder01Icon} strokeWidth={1.8} />
          </EmptyMedia>
          <EmptyTitle>No projects yet</EmptyTitle>
          <EmptyDescription>
            Publish a Jujutsu repository from a local workspace using the Shelter CLI.
          </EmptyDescription>
        </EmptyHeader>
        <EmptyContent>
          <Snippet prompt className="w-full">
            {"shl project create <owner>/<name>"}
          </Snippet>
        </EmptyContent>
      </Empty>
    );
  }

  return (
    <ItemGroup variant="outline" className="bg-card">
      {rows.map((project) => (
        <Item key={project.id}>
          <ItemContent>
            <ItemTitle className="font-mono">{project.path}</ItemTitle>
            {project.description && <ItemDescription>{project.description}</ItemDescription>}
          </ItemContent>
          <ItemActions>
            <Badge tone="neutral" size="sm">
              <span className="font-mono">{project.defaultBookmark}</span>
            </Badge>
            <span className="font-mono text-caption text-muted-foreground">op #{project.opSeq}</span>
            <time
              dateTime={project.updatedAt}
              className="text-caption text-muted-foreground"
              suppressHydrationWarning
            >
              {new Date(project.updatedAt).toLocaleString()}
            </time>
          </ItemActions>
        </Item>
      ))}
    </ItemGroup>
  );
}

"use client";

import Folder01Icon from "@hugeicons/core-free-icons/Folder01Icon";
import { HugeiconsIcon } from "@hugeicons/react";
import type { ProjectSummary } from "$/projects";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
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
import { projectHref } from "@/lib/project-route";

/**
 * The hosted projects listed from the server's SeaORM `projects` table, or those that match
 * `query` when the search bar filters them.
 */
export function ProjectList({ projects, query }: { projects: ProjectSummary[]; query: string }) {
  if (projects.length === 0 && query) {
    return (
      <Empty className="border border-dashed border-border bg-card">
        <EmptyHeader>
          <EmptyTitle>No matching projects</EmptyTitle>
          <EmptyDescription>No project has “{query}” in its name or description.</EmptyDescription>
        </EmptyHeader>
        <EmptyContent>
          <Button size="sm" variant="secondary" render={<a href="/" />}>Clear search</Button>
        </EmptyContent>
      </Empty>
    );
  }
  if (projects.length === 0) {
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
      {projects.map((project) => (
        <Item key={project.id} render={<a href={projectHref(project.path)} data-list-row />}>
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

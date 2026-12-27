"use client";

import Folder01Icon from "@hugeicons/core-free-icons/Folder01Icon";
import { HugeiconsIcon } from "@hugeicons/react";
import type { ProjectSummary } from "$/projects";
import { EmptyState } from "@/components/empty-state";
import { siteLinks } from "@/components/shell/links";
import { Time } from "@/components/time";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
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

/** The projects, or a message when none match `query`. */
export function ProjectList({ projects, query, visiting = false }: { projects: ProjectSummary[]; query: string; visiting?: boolean }) {
  if (projects.length === 0 && query) {
    return (
      <EmptyState
        title="No matching projects"
        action={<Button size="sm" variant="secondary" render={<a href={siteLinks.home} />}>Clear search</Button>}
      >
        No project has “{query}” in its name or description.
      </EmptyState>
    );
  }
  if (projects.length === 0 && visiting) {
    return <EmptyState title="No public projects">Sign in to see the projects of this server.</EmptyState>;
  }
  if (projects.length === 0) {
    return (
      <EmptyState
        title="No projects yet"
        icon={<HugeiconsIcon icon={Folder01Icon} strokeWidth={1.8} />}
        action={
          <Snippet prompt className="w-full">
            {"shl project create <owner>/<name>"}
          </Snippet>
        }
      >
        Publish a Jujutsu repository from a local workspace using the Shelter CLI.
      </EmptyState>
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
            <Badge tone="neutral" size="sm" className="max-sm:hidden">
              <span className="font-mono">{project.defaultBookmark}</span>
            </Badge>
            <span className="font-mono text-caption text-muted-foreground max-sm:hidden">op #{project.opSeq}</span>
            <Time value={project.updatedAt} format="dateTime" className="text-caption text-muted-foreground" />
          </ItemActions>
        </Item>
      ))}
    </ItemGroup>
  );
}

"use client";

import { type LiveValue, useLive } from "@treatjs/live";
import type { Project } from "$/projects";

/**
 * The hosted projects. It shows the rows of the server render during hydration, then the rows of
 * the live table, so a project created or pushed elsewhere appears without a reload.
 */
export function ProjectList({ value }: { value: LiveValue<Project> }) {
  const { rows } = useLive(value);
  if (rows.length === 0) {
    return (
      <p>
        None yet. Publish one from a jj workspace with{" "}
        <code>shl project create &lt;server&gt;/&lt;owner&gt;/&lt;name&gt;</code>.
      </p>
    );
  }
  return (
    <ul>
      {rows.map((project) => (
        <li key={project.id}>
          <code>{project.path}</code> ({project.defaultBookmark}, operation {project.opSeq}, updated{" "}
          <time dateTime={project.updatedAt}>{new Date(project.updatedAt).toLocaleString()}</time>)
          {project.description && <> — {project.description}</>}
        </li>
      ))}
    </ul>
  );
}

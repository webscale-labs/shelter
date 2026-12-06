import type { PageProps } from "./$types";

/**
 * A path below a project that names none of its pages. It gets the project's `not-found.tsx`,
 * inside the project shell, instead of the site's 404.
 */
export default function ProjectPageNotFound({ response }: PageProps) {
  return response.notFound();
}

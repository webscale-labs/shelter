import { shellViewer } from "$/viewer";
import { NewProjectForm } from "@/components/new-project-form";

/** Creating a project under the viewer's name. */
export default async function NewProjectPage() {
  const viewer = await shellViewer();
  return <NewProjectForm owner={viewer.username} />;
}

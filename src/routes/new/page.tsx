import { shellViewer } from "$/viewer";
import { NewProjectForm } from "@/components/new-project-form";

export default async function NewProjectPage() {
  const viewer = await shellViewer();
  return <NewProjectForm owner={viewer.username} />;
}

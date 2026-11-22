import { overview } from "$/overview";
import { allProjects } from "$/projects";
import { ProjectList } from "../components/project-list";

export default async function Home() {
  const [{ version, store }, live] = await Promise.all([overview(), allProjects()]);
  return (
    <main>
      <h1>Shelter</h1>
      <p>
        shelter-server {version}, a jj-native project host. The API is at{" "}
        <a href="/api/v1/info">/api/v1/info</a>. Projects live in <code>{store}</code>.
      </p>
      <h2>Projects</h2>
      <ProjectList value={live} />
    </main>
  );
}

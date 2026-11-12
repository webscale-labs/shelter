import { greeting } from "$/welcome";
import { Counter } from "../components/counter";

export default async function Home() {
  return (
    <main>
      <h1>Shelter</h1>
      <p>{await greeting()}</p>
      <Counter />
    </main>
  );
}

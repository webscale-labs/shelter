import { SearchArea } from "@/components/shell/command-palette";
import { Empty, EmptyDescription, EmptyHeader, EmptyTitle } from "@/components/ui/empty";

/** The releases of a project, not built yet. */
export default function ReleasesPage() {
  return (
    <>
      <SearchArea />
      <Empty className="border border-dashed border-border bg-card">
        <EmptyHeader>
          <EmptyTitle>Releases</EmptyTitle>
          <EmptyDescription>This page of the project isn't built yet.</EmptyDescription>
        </EmptyHeader>
      </Empty>
    </>
  );
}

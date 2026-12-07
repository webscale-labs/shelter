import { issueDetail } from "$/issues";
import { IssueEditor } from "@/components/issue-editor";
import { Card } from "@/components/ui/card";
import { projectHref, projectPath } from "@/lib/project-route";
import type { PageProps } from "./$types";

export default async function EditIssuePage({ request, response }: PageProps) {
  const path = projectPath(request.params);
  const number = Number(request.params.number);
  if (!Number.isInteger(number) || number <= 0 || number > 2147483647) return response.notFound();
  const detail = await issueDetail(path, number);
  if (!detail?.canChangeState) return response.notFound();
  const href = projectHref(path, "/issues/[number]", { number });
  return (
    <section className="flex w-full max-w-3xl flex-col gap-4">
      <a href={href} className="w-fit rounded-sm text-caption font-bold text-muted-foreground focus-ring hover:text-foreground">← Back to issue</a>
      <h1 className="font-display text-[24px]/[32px]">Edit issue #{number}</h1>
      <Card className="min-w-0 p-4 md:p-5">
        <IssueEditor initial={{ path, number, title: detail.summary.title, body: detail.body }} cancelHref={href} />
      </Card>
    </section>
  );
}

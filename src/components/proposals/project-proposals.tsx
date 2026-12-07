import type { ProposalDetail, ProposalGroup } from "$/proposals/dto";
import type { ProposalReviewProgress, ProposalTimelineItem } from "$/proposals/reviews";
import { proposalCheck } from "$/ci";
import { proposalDetail, proposalReviewProgress, proposalTimeline } from "$/proposals/rpc";
import { userAvatars } from "$/profiles";
import { proposalThreads } from "$/proposals/threads";
import { LiningFigures } from "@/components/lining-figures";
import { Markdown } from "@/components/markdown";
import { siteLinks } from "@/components/shell/links";
import { Avatar, AvatarFallback, AvatarImage } from "@/components/ui/avatar";
import { Badge } from "@/components/ui/badge";
import { Card } from "@/components/ui/card";
import { Snippet } from "@/components/ui/snippet";
import { SearchArea } from "@/components/shell/command-palette";
import { changeHref, codeHref, commitRev, projectHref, rawHref, resolveRepoPath, scopedNumber } from "@/lib/project-route";
import { cn } from "@/lib/utils";

import { CiRunControls } from "./ci-run-controls";
import { CutPoint, GroupReadiness, MergeProposalControls, ProposalCheckout, ProposalComposer, ProposalMenu } from "./conversation-controls";
import { ProposalChanges, ProposalEvolution, ProposalFiles } from "./review-tabs";

type Query = { get(name: string): string | null };
const tabs = [["conversation", "Conversation"], ["files", "Files"], ["changes", "Changes"], ["evolution", "Evolution"], ["checks", "Checks"]] as const;
const stateLabels = { open: "Open", draft: "Draft", merged: "Merged", closed: "Closed" };
const stateTones = { open: "success", draft: "warning", merged: "accent", closed: "neutral" } as const;
const verdictLabels = { approved: "Approved", commented: "Commented", changes_requested: "Changes requested" };
const eventLabels = {
  cut_added: "added a cut point", cut_moved: "moved a cut point", cut_removed: "removed a cut point",
  cut_reconciled: "reconciled the cut points", group_updated: "updated a merge group", group_merged: "merged a group", state_changed: "changed the proposal state",
};
const revisionLabels = { opened: "opened revision", pushed: "pushed revision", auto_rebased: "auto-rebased the stack in revision", group_merged: "recorded a merge in revision" };
const cutProblems = { not_in_stack: "no longer in the stack", head: "now at the head", not_choke_point: "no longer separates the stack", divergent: "has divergent commits", duplicate: "is a duplicate" };
const gateErrors = { source_missing: "The proposal’s source ref is missing or conflicted", target_missing: "The target bookmark is missing or conflicted", stack_unavailable: "The stack could not be read" };
const sideLayout = "grid min-w-0 items-start gap-4 lg:grid-cols-[minmax(0,1fr)_300px]";
const caption = "text-caption text-muted-foreground";
const sidebar = "gap-2 p-3.5";

export type ProposalTab = (typeof tabs)[number][0];

/** The page `tab` of the proposal `number` (as the route gives it) of the project at `path`. */
export async function ProjectProposal({ path, number: id, tab: active, searchParams, notFound }: {
  path: string; number: string; tab: ProposalTab; searchParams: Query; notFound: () => React.ReactNode;
}) {
  const number = scopedNumber(id);
  if (number === null) return notFound();
  let detail: ProposalDetail;
  try {
    detail = await proposalDetail(path, number);
  } catch (error) {
    if (error && typeof error === "object" && "code" in error && error.code === "proposal-not-found") return notFound();
    throw error;
  }
  const item = detail.proposal;
  const progress = await proposalReviewProgress(path, number);
  const props = { path, detail, progress, searchParams };
  const base = projectHref(path, "/proposals/[number]", { number });
  const next = detail.groups.find((group) => group.gates?.is_next);
  const conflict = detail.commits.find((change) => change.conflicted);
  const counts = { conversation: null, files: item.state === "merged" ? null : progress.file_count, changes: item.change_count, evolution: item.revision, checks: null };
  return (
    <section aria-label="Proposal detail" className="flex min-w-0 flex-col gap-5">
      <SearchArea />
      <header className="grid min-w-0 gap-3">
        <a className={`${caption} w-fit hover:underline`} href={projectHref(path, "/proposals")}>← All proposals</a>
        <div className="flex flex-wrap items-center justify-between gap-3">
          <div className="grid min-w-0 gap-2">
            <h1 className="text-xl wrap-break-word">{item.title} <span className="text-muted-foreground">#{item.number}</span></h1>
            <div className={`flex flex-wrap items-center gap-x-2 gap-y-1 ${caption}`}>
              <Badge size="sm" tone={stateTones[item.state]}>
                {stateLabels[item.state]}{item.state !== "merged" && item.merged_groups > 0 && ` · ${item.merged_groups}/${item.group_count} groups merged`}
              </Badge>
              <Badge size="sm" className="max-w-full truncate font-mono">{item.source_ref} → {item.to_bookmark}</Badge>
              <span>proposed by <a className="hover:underline" href={siteLinks.profile(item.author)}>{item.author}</a> · <DateText value={item.created_at} /></span>
              {item.change_count !== null && <span>· {item.change_count} {item.change_count === 1 ? "change" : "changes"}</span>}
              {item.revision !== null && <span>· revision {item.revision}</span>}
              {item.closes.map((issue) => <a key={issue} className="hover:underline" href={projectHref(path, "/issues/[number]", { number: issue })}>· closes #{issue}</a>)}
            </div>
          </div>
          <div className="flex flex-wrap items-center gap-2">
            <ProposalCheckout detail={detail} />
            <ProposalMenu key={item.updated_at} path={path} detail={detail} />
          </div>
        </div>
      </header>
      <nav aria-label="Proposal sections" className="flex gap-3 overflow-x-auto border-b sm:gap-4">
        {tabs.map(([tab, label]) => (
          <a key={tab} href={tab === "conversation" ? base : projectHref(path, `/proposals/[number]/${tab}`, { number })} aria-current={tab === active ? "page" : undefined}
            className={cn("focus-ring flex shrink-0 items-center gap-1.5 border-b-2 border-transparent px-1.5 py-2 text-label text-muted-foreground hover:text-foreground", tab === active && "border-primary text-foreground")}>
            {label}{counts[tab] !== null && <span className={caption}>{counts[tab]}</span>}
          </a>
        ))}
      </nav>
      {item.gate_error && <Card role="status" className="border-warning/60 bg-secondary">
        <p className="font-semibold">{gateErrors[item.gate_error]}</p>
        <p className={caption}>Showing the last available revision. Merge gates can’t be evaluated until the current stack is readable.</p>
      </Card>}
      {conflict && (item.state === "open" || item.state === "draft") && (
        <ConflictNotice detail={detail} changeHref={`${base}/changes?${new URLSearchParams({ change: conflict.change_id })}`} />
      )}
      {active === "files" ? <ProposalFiles {...props} />
        : active === "changes" ? <ProposalChanges {...props} />
          : active === "evolution" ? <ProposalEvolution {...props} />
            : active === "checks" ? <Checks path={path} number={item.number} detail={detail} base={base} groupId={searchParams.get("group")} />
              : <Conversation path={path} detail={detail} progress={progress} base={base} next={next} />}
    </section>
  );
}

function DateText({ value }: { value: string }) {
  const days = Math.floor((Date.now() - new Date(value).getTime()) / 86_400_000);
  const text = days <= 0 ? "today" : days === 1 ? "yesterday" : days < 7 ? `${days} days ago` : new Intl.DateTimeFormat("en", { dateStyle: "medium", timeZone: "UTC" }).format(new Date(value));
  return <time dateTime={value} title={value}>{text}</time>;
}

function Actor({ name, avatarUrl }: { name: string | null; avatarUrl?: string | null }) {
  const label = name ?? "Shelter";
  const contents = <><Avatar size="sm">{avatarUrl && <AvatarImage src={avatarUrl} alt="" />}<AvatarFallback aria-hidden>{label[0]?.toUpperCase()}</AvatarFallback></Avatar>{label}</>;
  const className = "inline-flex items-center gap-2 font-semibold";
  return name === null ? <span className={className}>{contents}</span> : (
    <a href={siteLinks.profile(name)} className={`${className} hover:underline`}>{contents}</a>
  );
}

function ConflictNotice({ detail, changeHref }: { detail: ProposalDetail; changeHref: string }) {
  const { proposal: item } = detail;
  const quote = (value: string) => `'${value.replaceAll("'", "'\\''")}'`;
  const fromCli = item.source_kind === "anonymous";
  const fetch = fromCli ? `shl pr checkout ${item.number}` : `shl fetch -b ${quote(item.source_ref)}`;
  const edit = item.head_commit_id ? `\njj edit ${quote(commitRev(item.head_commit_id))}` : "";
  return (
    <Card className="border-destructive/65 bg-secondary">
      <strong>This proposal contains conflicts</strong>
      <p>Resolve the conflicts locally and push a new revision. <a href={changeHref} className="underline">Inspect the conflicted change</a>.</p>
      <Snippet prompt copyButton="text">{`${fetch}${fromCli ? "" : edit}\njj resolve\n${fromCli ? "shl pr" : `shl push -b ${quote(item.source_ref)}`}`}</Snippet>
    </Card>
  );
}

async function Conversation({ path, detail, progress, base, next }: {
  path: string; detail: ProposalDetail; progress: ProposalReviewProgress; base: string; next?: ProposalGroup;
}) {
  const item = detail.proposal;
  const active = item.state === "open" || item.state === "draft";
  const [timeline, threads] = await Promise.all([
    proposalTimeline(path, item.number),
    active ? proposalThreads(path, item.number, null) : null,
  ]);
  const pendingCount = threads?.threads.reduce((total, thread) => total + thread.comments.filter((comment) => comment.pending).length, 0) ?? 0;
  const reviews = new Map<string, NonNullable<ProposalTimelineItem["review"]>>();
  for (const { review } of timeline) if (review) reviews.set(`${review.author}\0${review.group_id ?? ""}`, review);
  const people = new Set([item.author, ...timeline.flatMap((entry) => [entry.actor, entry.review?.author].filter((name) => name != null))]);
  const avatars = new Map((await userAvatars([...people])).map((person) => [person.username, person.avatarUrl]));
  return (
    <div className={sideLayout}>
      <div className="flex min-w-0 flex-col gap-3.5">
        <Card className="gap-3 p-4">
          <div className="flex flex-wrap items-center gap-2"><Actor name={item.author} avatarUrl={avatars.get(item.author)} /><span className={caption}>opened <DateText value={item.created_at} /></span></div>
          {detail.body ? <ProposalMarkdown path={path} head={item.head_commit_id} text={detail.body} /> : <p className={caption}>No description provided.</p>}
        </Card>
        <MergeStack path={path} detail={detail} base={base} />
        {timeline.map((entry, index) => <Activity key={`${entry.created_at}:${index}`} path={path} entry={entry} detail={detail} base={base} avatars={avatars} />)}
        <Card className="p-4"><ProposalComposer path={path} detail={detail} progress={progress} pendingCount={pendingCount} /></Card>
      </div>
      <aside className="grid min-w-0 gap-2.5" aria-label="Proposal information">
        <MergeStatus detail={detail} path={path} next={next} />
        <Card className={sidebar}>
          <h2 className="font-semibold">Reviewers</h2>
          {reviews.size === 0 ? <p className={caption}>No reviews yet.</p> : [...reviews.values()].map((review) => {
            const groupIndex = detail.groups.findIndex((group) => group.id === review.group_id);
            return <div key={review.id} className="flex flex-wrap items-center justify-between gap-1.5"><Actor name={review.author} avatarUrl={avatars.get(review.author)} /><span className={caption}>{verdictLabels[review.state]}{groupIndex !== -1 && <LiningFigures>{` · Group ${groupIndex + 1}`}</LiningFigures>}</span></div>;
          })}
        </Card>
        {detail.issues.length > 0 && <Card className={sidebar}>
          <h2 className="font-semibold">Closes</h2>
          <ul className="grid gap-1.5">{detail.issues.map((issue) => <li key={issue.number}><a className="hover:underline" href={projectHref(path, "/issues/[number]", { number: issue.number })}>#{issue.number} {issue.title}</a><span className={caption}> · {issue.state}</span></li>)}</ul>
        </Card>}
      </aside>
    </div>
  );
}

function MergeStack({ path, detail, base }: { path: string; detail: ProposalDetail; base: string }) {
  const item = detail.proposal;
  const grouped = detail.groups.length > 1;
  const active = item.state === "open" || item.state === "draft";
  const edits = detail.can_edit && active;
  const cuts = new Set(detail.groups.filter((group) => group.state !== "merged").map((group) => group.boundary_change_id));
  const addable = detail.valid_cuts.filter((change) => !cuts.has(change));
  const addableSet = new Set(addable);
  let offset = 0;
  return (
    <Card className="gap-0 overflow-hidden p-0">
      <div className="flex flex-wrap items-center justify-between gap-x-4 gap-y-1 px-4 py-3">
        <h2 className="font-semibold">{grouped ? `Merge stack · ${detail.groups.length} groups` : item.state === "merged" ? `Merged into ${item.to_bookmark}` : `Merges ${item.change_count ?? 0} changes into ${item.to_bookmark}`}</h2>
        <p className={caption}>Oldest first{item.base_commit_id && <> · based on {item.to_bookmark} <code>{item.base_commit_id.slice(0, 8)}</code></>}</p>
      </div>
      {detail.groups.length === 0 && <p className={`border-t p-4 ${caption}`}>No merge groups to show.</p>}
      {detail.groups.map((group, index) => {
        const groupLabel = `Group ${index + 1}${group.title ? ` · ${group.title}` : ""}`;
        if (group.state === "merged") return (
          <a key={group.id} href={`${base}/files?${new URLSearchParams({ group: group.id })}`} className="flex flex-wrap items-center gap-2 border-t px-4 py-3 hover:bg-secondary/60">
            <Badge tone="success" size="sm">✓ Merged</Badge><span className="font-semibold"><LiningFigures>{groupLabel}</LiningFigures></span>
            <span className={`ml-auto ${caption}`}>{group.change_ids.length} changes landed{group.merged_by && ` by ${group.merged_by}`} · View diff ›</span>
          </a>
        );
        const commits = detail.commits.slice(offset, offset + group.change_ids.length);
        offset += group.change_ids.length;
        return (
          <div key={group.id || index}>
            {grouped && <div className="flex flex-wrap items-center gap-2 border-t bg-secondary/60 px-4 py-2">
              {group.state === "draft" || group.gates?.draft ? <Badge size="sm" tone="warning">Draft</Badge> : group.gates?.is_next && <Badge size="sm" tone="success">Next to merge</Badge>}
              <h3 className="font-semibold"><LiningFigures>{groupLabel}</LiningFigures></h3>
              <span className={`ml-auto ${caption}`}>{group.approved_by.length > 0 && `Approved by ${group.approved_by.join(", ")} · `}{group.change_ids.length} {group.change_ids.length === 1 ? "change" : "changes"}</span>
              {edits && item.state === "open" && group.id && <GroupReadiness path={path} number={item.number} id={group.id} draft={group.state === "draft"} />}
            </div>}
            {commits.map((commit) => {
              const id = commit.change_id;
              return <div key={commit.commit_id}>
                <a href={`${base}/changes?${new URLSearchParams({ change: id })}`} className="flex items-center gap-2.5 border-t px-4 py-2.5 hover:bg-secondary/60">
                  <span aria-hidden className="text-muted-foreground">{commit.conflicted ? "×" : "◇"}</span>
                  <code className="shrink-0 text-caption">{id.slice(0, 8)}</code>
                  <span className="min-w-0 flex-1 wrap-break-word">{commit.description || "(no description)"}</span>
                  {commit.verified_signer
                    ? <span className="shrink-0 text-caption text-success">✓ signed by {commit.verified_signer}</span>
                    : commit.signed && <span className="shrink-0 text-caption text-warning">unverified signature</span>}
                  {commit.conflicted && <Badge tone="danger" size="sm">Conflict</Badge>}
                </a>
                {edits && addableSet.has(id) && <CutPoint path={path} number={item.number} change={id} alternatives={[]} />}
              </div>;
            })}
            {group.boundary_change_id && (edits
              ? <CutPoint path={path} number={item.number} change={group.boundary_change_id} existing alternatives={addable} />
              : <p className={`border-t px-4 py-1 ${caption}`}>✂ Cut point after <code>{group.boundary_change_id.slice(0, 8)}</code></p>)}
          </div>
        );
      })}
      {detail.cut_issues.map(({ change_id, problem }) => <div key={change_id} className="border-t">
        <p className="px-4 py-2 text-caption text-warning">Cut after <code>{change_id.slice(0, 8)}</code> {cutProblems[problem]}.</p>
        {edits && <CutPoint path={path} number={item.number} change={change_id} existing alternatives={addable} />}
      </div>)}
    </Card>
  );
}

function ProposalMarkdown({ path, head, text }: { path: string; head: string | null; text: string }) {
  return <Markdown text={text}
    resolveLink={(url) => {
      const file = resolveRepoPath("proposal.md", url);
      return head && file ? codeHref(path, commitRev(head), file) : null;
    }}
    resolveImage={(url) => {
      const file = resolveRepoPath("proposal.md", url);
      return head && file ? rawHref(path, head, file) : null;
    }} />;
}

function Activity({ path, entry, detail, base, avatars }: {
  path: string; entry: ProposalTimelineItem; detail: ProposalDetail; base: string; avatars: ReadonlyMap<string, string | null>;
}) {
  const actor = entry.actor ?? "Shelter";
  if (entry.comment || entry.review) {
    const review = entry.review;
    const group = review ? detail.groups.findIndex((group) => group.id === review.group_id) : -1;
    const body = entry.comment?.body ?? review?.body;
    return (
      <Card className="gap-2.5 p-4">
        <div className="flex flex-wrap items-center gap-2">
          <Actor name={entry.actor} avatarUrl={entry.actor ? avatars.get(entry.actor) : null} />
          {review && <Badge size="sm" tone={review.state === "approved" ? "success" : review.state === "changes_requested" ? "warning" : "neutral"}>{verdictLabels[review.state]}{group >= 0 && <LiningFigures>{` Group ${group + 1}`}</LiningFigures>}</Badge>}
          <span className={caption}><DateText value={entry.created_at} />{review?.revision && ` · revision ${review.revision}`}</span>
        </div>
        {body && <ProposalMarkdown path={path} head={detail.proposal.head_commit_id} text={body} />}
        {review && review.comment_count > 0 && <a className={`${caption} hover:underline`} href={`${base}/files`}>{review.comment_count} inline {review.comment_count === 1 ? "comment" : "comments"}</a>}
      </Card>
    );
  }
  if (entry.revision?.trigger === "opened") return null;
  return (
    <p className={`flex flex-wrap items-center gap-x-2 px-4 ${caption}`}>
      <span className="rounded-full border bg-secondary px-1.5 py-0.5" aria-hidden>{entry.revision ? "↻" : "◇"}</span>
      <span>{actor} {entry.event ? eventLabels[entry.event.kind] : entry.revision ? `${revisionLabels[entry.revision.trigger]} ${entry.revision.version}` : ""}</span>
      <DateText value={entry.created_at} />
      {entry.revision && entry.revision.version > 1 && <a className="underline" href={`${base}/evolution?${new URLSearchParams({ to: String(entry.revision.version) })}`}>View interdiff</a>}
    </p>
  );
}

function MergeStatus({ detail, path, next }: { detail: ProposalDetail; path: string; next?: ProposalGroup }) {
  const item = detail.proposal;
  const gates = next?.gates;
  const grouped = detail.groups.length > 1;
  const groupNumber = next ? detail.groups.indexOf(next) + 1 : null;
  if (item.state === "merged") return (
    <Card className={sidebar}>
      <h2 className="font-semibold text-success">✓ Merged into {item.to_bookmark}</h2>
      <p className={caption}>{item.change_count ?? 0} changes landed{item.merged_at && <> · <DateText value={item.merged_at} /></>}.</p>
      {item.head_commit_id && <a className="font-mono text-caption hover:underline" href={changeHref(path, item.head_commit_id)}>{item.head_commit_id.slice(0, 8)} ↗</a>}
    </Card>
  );
  return (
    <Card className={sidebar}>
      <h2 className="font-semibold">{item.state === "closed" ? "Proposal closed" : item.state === "draft" ? "Draft proposal" : gates?.mergeable ? "Ready to merge" : "Merge status"}{grouped && groupNumber && <LiningFigures>{` · Group ${groupNumber}`}</LiningFigures>}</h2>
      {gates ? <>
        <ul className="grid gap-1.5 text-caption">
          <Gate pass={gates.checks.satisfied}>{checkGateLabel(gates.checks)}</Gate>
          <Gate pass={gates.approvals.satisfied}>{gates.approvals.count}/{gates.approvals.required} required approvals{next.approved_by.length > 0 && ` · ${next.approved_by.join(", ")}`}</Gate>
          <Gate pass={gates.conflicts.conflicted_change_ids.length === 0}>{gates.conflicts.conflicted_change_ids.length ? `${gates.conflicts.conflicted_change_ids.length} conflicted ${gates.conflicts.conflicted_change_ids.length === 1 ? "change" : "changes"}${gates.conflicts.enforced ? " (merge blocked)" : " (allowed by policy)"}` : "No conflicts in the stack"}</Gate>
          <Gate pass={gates.signatures.unverified_change_ids.length === 0}>{gates.signatures.unverified_change_ids.length ? `${gates.signatures.unverified_change_ids.length} ${gates.signatures.unverified_change_ids.length === 1 ? "change" : "changes"} without a verified signature${gates.signatures.required ? " (signatures required)" : " (signatures optional)"}` : "All changes have verified signatures"}</Gate>
        </ul>
        {item.state === "open" && <MergeProposalControls path={path} detail={detail} />}
        {!gates.role.satisfied && <p className={caption}>Only {gates.role.required}s or users with a higher project role can merge.</p>}
        {grouped && detail.groups.some((group) => group.state !== "merged" && group.id !== next.id) && <p className={caption}>Remaining groups rebase onto {item.to_bookmark}. The proposal stays open until all groups land.</p>}
      </> : <p className={caption}>{item.state === "closed" ? "Reopen it to resume review and merging." : "Merge gates are unavailable for this stack."}</p>}
    </Card>
  );
}

function checkGateLabel(checks: NonNullable<ProposalGroup["gates"]>["checks"]): string {
  switch (checks.status) {
    case "not_required": return "Checks not required";
    case "not_configured": return "Checks required · no CI on this server";
    case "passed": return "Checks passed for this candidate";
    case "pending": return "Checks running";
    case "missing": return "Checks needed for this candidate";
    case "failed": return "Checks failed";
  }
}

function checksCaption(status: string | undefined): string {
  switch (status) {
    case "not_required": return "This project does not require checks to merge.";
    case "not_configured": return "Checks are required, but this server runs no sandbox CI.";
    case "passed": return "The current candidate has a passing check.";
    case "pending": return "A check of this candidate is running.";
    case "missing": return "A passing check of this exact base and tip is needed before merging.";
    case "failed": return "The check of this candidate failed; rerun it after a fix.";
    default: return "Checks are required to merge.";
  }
}

function Gate({ pass, children }: { pass: boolean; children: React.ReactNode }) {
  return <li className="flex items-baseline gap-1.5"><span aria-hidden className={pass ? "text-success" : "text-warning"}>{pass ? "✓" : "–"}</span>{children}</li>;
}

async function Checks({ path, number, detail, base, groupId }: {
  path: string; number: number; detail: ProposalDetail; base: string; groupId: string | null;
}) {
  const head = detail.proposal.head_commit_id;
  const group = detail.groups.find((entry) => entry.id === groupId)
    ?? detail.groups.find((entry) => entry.tip_commit_id === head);
  const groupNumber = group ? detail.groups.indexOf(group) + 1 : null;
  const tip = group?.tip_commit_id ?? head;
  const configured = group?.gates?.checks.status;
  const unreadable = detail.proposal.gate_error !== null;
  const active = detail.proposal.state === "open" || detail.proposal.state === "draft";
  const eligible = active && !unreadable && Boolean(group?.id) && group?.state !== "merged" && Boolean(group?.gates) && tip !== null;
  const check = tip ? await proposalCheck(path, number, tip) : null;
  return (
    <section aria-label="Checks" className="grid min-w-0 gap-4">
      {detail.groups.length > 1 && <nav aria-label="Check scope" className="flex flex-wrap gap-2">
        {detail.groups.map((entry, index) => <a key={entry.id || index} aria-current={entry === group ? "page" : undefined}
          className={cn("rounded-md border px-2.5 py-1.5 text-label hover:bg-secondary", entry === group && "border-primary bg-secondary")}
          href={`${base}/checks?${new URLSearchParams({ group: entry.id })}`}><LiningFigures>{`Group ${index + 1}`}</LiningFigures>{entry.state === "merged" ? " · Merged" : entry.gates?.is_next ? " · Next to merge" : entry.state === "draft" ? " · Draft" : ""}</a>)}
      </nav>}
      <div className={sideLayout}>
        {tip && check ? <CiRunControls key={tip} path={path} number={number} commit={tip} group={group?.id ?? ""} scope={groupNumber ? <LiningFigures>{`Group ${groupNumber}`}</LiningFigures> : "Proposal tip"}
          enabled={check.enabled} canRun={check.canRun} eligible={eligible} run={check.run} />
          : <Card className="p-4">
            <h2 className="font-semibold">Sandbox check</h2>
            <p className={caption}>No check target: this group has no boundary commit.</p>
            <p className={caption}>{checksCaption(configured)}</p>
          </Card>}
        <Card className={sidebar}>
          <h2 className="font-semibold">Check target</h2>
          {tip ? <>
            <a className="font-mono text-caption break-all hover:underline" href={changeHref(path, tip)}>{tip}</a>
            <p className={caption}>{!group ? "Automatic checks target the exact proposal tip." : unreadable ? "The stack cannot be read, so this target may be stale." : checksCaption(configured)}</p>
          </> : <p className={caption}>No boundary commit available.</p>}
        </Card>
      </div>
    </section>
  );
}

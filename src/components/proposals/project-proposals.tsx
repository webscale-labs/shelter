import { TreatServerError } from "@treatjs/client";
import type { ProposalDetail, ProposalGroup } from "$/proposals/dto";
import type { ProposalLinks } from "$/proposals/links";
import type { ProposalReviewProgress, ProposalTimelineItem } from "$/proposals/reviews";
import { visitorUser } from "$/auth";
import { proposalCheck } from "$/ci";
import type { DependencyGate, MergeGates, UnmergedDependency } from "$/proposals/stack";
import { locateProposal, proposalDetail, proposalLinks, proposalReviewProgress, proposalThreads, proposalTimeline } from "$/proposals/rpc";
import { userAvatars } from "$/profiles";
import { projectLiveStamp } from "$/live";
import { FlakeDependentsCard } from "@/components/ci/flake-dependents";
import { LiveRefresh } from "@/components/live-refresh";
import { LiningFigures } from "@/components/lining-figures";
import { Markdown } from "@/components/markdown";
import { siteLinks } from "@/components/shell/links";
import { OutlineBar } from "@/components/shell/outline";
import { SignInCard, WithAccount } from "@/components/shell/visiting";
import { BackLink } from "@/components/text-links";
import { Time } from "@/components/time";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { Snippet } from "@/components/ui/snippet";
import { shellWord } from "@/lib/commands";
import { SearchArea } from "@/components/shell/command-palette";
import { plural, shortId } from "@/lib/format";
import { changeHref, codeHref, commitRev, projectHref, projectPath, proposalHref, rawHref, resolveRepoPath, rootPath, scopedNumber, subprojectSlug, withSearch } from "@/lib/project-route";
import { PROPOSAL_STATES } from "@/lib/proposal-states";
import { cn } from "@/lib/utils";

import { CiRunControls } from "./ci-run-controls";
import { ProposalNixImpact } from "./nix-impact";
import { CutPoint, GroupReadiness, MergeProposalControls, ProposalCheckout, ProposalComposer, ProposalMenu } from "./conversation-controls";
import { Gate } from "./gate";
import { LinkedProposals } from "./linked-proposals";
import { MergeSetControls } from "./merge-set";
import { PersonAvatar } from "./person-avatar";
import { RepoTag } from "./repo-tag";
import { CHECKS, COMPLEXITY, conflictsLabel, groupCommits, groupNumber, hiddenProposals, isActiveState, pendingCommentCount, proposalRef, signaturesLabel, unmergedGroups } from "./review-data";
import { ProposalChanges, ProposalEvolution, ProposalFiles } from "./review-tabs";
import { CommitSignature } from "./signature";
import { AppLogButton } from "@/components/site-app";
import { OnlineData, PreviewLink, PreviewNotice } from "./site-preview";

type Query = { get(name: string): string | null };
const tabs = [["conversation", "Conversation"], ["files", "Files"], ["changes", "Changes"], ["evolution", "Evolution"], ["checks", "Checks"]] as const;
const verdictLabels = { approved: "Approved", commented: "Commented", changes_requested: "Changes requested" };
const eventLabels = {
  cut_added: "added a cut point", cut_moved: "moved a cut point", cut_removed: "removed a cut point",
  cut_reconciled: "reconciled the cut points", group_updated: "updated a merge group", group_merged: "merged a group", state_changed: "changed the proposal state",
  link_added: "linked another proposal", link_removed: "removed a link to another proposal",
};
const revisionLabels = { opened: "opened revision", pushed: "pushed revision", group_merged: "recorded a merge in revision" };
const cutProblems = { not_in_stack: "no longer in the stack", head: "now at the head", not_choke_point: "no longer separates the stack", divergent: "has divergent commits", duplicate: "is a duplicate" };
const gateErrors = { source_missing: "The proposal’s source ref is missing or conflicted", target_missing: "The target bookmark is missing or conflicted", stack_unavailable: "The stack could not be read" };
const sideLayout = "grid min-w-0 items-start gap-4 lg:grid-cols-[minmax(0,1fr)_300px]";
const caption = "text-caption text-muted-foreground";
const sidebar = "gap-2 p-3.5";

type ProposalTab = (typeof tabs)[number][0];
/** The tabs of a visitor: the others compare any two revisions, or start checks. */
const VISITOR_TABS: readonly ProposalTab[] = ["conversation", "files", "changes"];
type TabHrefs = Record<ProposalTab, string>;

/**
 * The page `tab` of the proposal that the route `request` names, of its project or of one of the
 * project's subprojects. Everything below takes the path of the repository that has the proposal.
 */
export async function ProjectProposal({ request: { params, searchParams }, response, tab: active }: {
  request: { params: { owner: string; project: string; number: string }; searchParams: Query };
  response: { notFound: () => React.ReactNode };
  tab: ProposalTab;
}) {
  const project = projectPath(params);
  const number = scopedNumber(params.number);
  if (number === null) return response.notFound();
  let path: string;
  let detail: ProposalDetail;
  try {
    path = await locateProposal(project, number);
    detail = await proposalDetail(path, number);
  } catch (error) {
    if (error instanceof TreatServerError && error.code === "proposal-not-found") return response.notFound();
    throw error;
  }
  const item = detail.proposal;
  // A change in a subproject touches its parent too.
  // A visitor's page doesn't refresh by itself: each one would hold a connection.
  const visiting = (await visitorUser()) === null;
  const [progress, live] = await Promise.all([proposalReviewProgress(path, number), visiting ? null : projectLiveStamp.reactive(project)]);
  const props = { path, detail, progress, searchParams, visiting };
  const hrefs: TabHrefs = {
    conversation: proposalHref(path, number),
    files: proposalHref(path, number, "files"),
    changes: proposalHref(path, number, "changes"),
    evolution: proposalHref(path, number, "evolution"),
    checks: proposalHref(path, number, "checks"),
  };
  const next = detail.groups.find((group) => group.gates?.is_next);
  const conflict = detail.commits.find((change) => change.conflicted);
  const counts = { conversation: null, files: item.state === "merged" ? null : progress.file_count, changes: item.change_count, evolution: item.revision, checks: null };
  // The router keeps the client state of a route from one of its pages to the next, so without the key
  // a form here would still write to the proposal that linked to this one. The tabs share the key.
  return (
    <section key={`${path}#${number}`} aria-label="Proposal detail" className="flex min-w-0 flex-col gap-5">
      <SearchArea />
      {live && <LiveRefresh seed={live} />}
      <header className="grid min-w-0 gap-3">
        <BackLink href={projectHref(project, "/proposals")}>← All proposals</BackLink>
        <div className="flex flex-wrap items-center justify-between gap-3">
          <div className="grid min-w-0 gap-2">
            <h1 className="text-xl wrap-break-word">{item.title} <span className="text-muted-foreground">#{item.number}</span></h1>
            <div className={`flex flex-wrap items-center gap-x-2 gap-y-1 ${caption}`}>
              <Badge size="sm" tone={PROPOSAL_STATES[item.state].tone}>
                {PROPOSAL_STATES[item.state].label}{item.state !== "merged" && item.merged_groups > 0 && ` · ${item.merged_groups}/${item.group_count} groups merged`}
              </Badge>
              <RepoTag repo={item.repo} />
              <Badge size="sm" className="max-w-full truncate font-mono">{item.source_ref} → {item.to_bookmark}</Badge>
              <span>proposed by <a className="hover:underline" href={siteLinks.profile(item.author)}>{item.author}</a> · <Time value={item.created_at} /></span>
              {item.change_count !== null && <span>· {item.change_count} {plural(item.change_count, "change")}</span>}
              {item.revision !== null && <span>· revision {item.revision}</span>}
              {item.closes.map((issue) => <a key={issue} className="hover:underline" href={projectHref(project, "/issues/[number]", { number: issue })}>· closes #{issue}</a>)}
            </div>
          </div>
          <div className="flex flex-wrap items-center gap-2">
            {detail.site_preview && <PreviewLink preview={detail.site_preview} head={item.head_commit_id} />}
            {detail.site_preview?.online?.app?.log && <AppLogButton path={path} proposal={item.number} />}
            <ProposalCheckout path={path} detail={detail} />
            <ProposalMenu path={path} detail={detail} />
          </div>
        </div>
        {detail.site_preview && <PreviewNotice path={path} number={item.number} preview={detail.site_preview} head={item.head_commit_id} />}
        {detail.site_preview?.online?.data && <OnlineData path={path} number={item.number} commit={detail.site_preview.online.commit_id} data={detail.site_preview.online.data} />}
      </header>
      <nav aria-label="Proposal sections" className="flex gap-3 overflow-x-auto border-b sm:gap-4">
        {tabs.map(([tab, label]) => (
          <a key={tab} href={hrefs[tab]} aria-current={tab === active ? "page" : undefined}
            className={cn("focus-ring flex shrink-0 items-center gap-1.5 border-b-2 border-transparent px-1.5 py-2 text-label text-muted-foreground hover:text-foreground", tab === active && "border-primary text-foreground", visiting && !VISITOR_TABS.includes(tab) && "hidden account:flex")}>
            {label}{counts[tab] !== null && <span className={caption}>{counts[tab]}</span>}
          </a>
        ))}
      </nav>
      {item.gate_error && <Card role="status" className="border-warning/60 bg-secondary">
        <p className="font-semibold">{gateErrors[item.gate_error]}</p>
        <p className={caption}>Showing the last available revision. Merge gates can’t be evaluated until the current stack is readable.</p>
      </Card>}
      {conflict && isActiveState(item.state) && (
        <ConflictNotice path={path} detail={detail} changeHref={withSearch(hrefs.changes, new URLSearchParams({ change: conflict.change_id }))} />
      )}
      {active === "files" ? <ProposalFiles {...props} />
        : active === "changes" ? <ProposalChanges {...props} />
          : active === "evolution" ? <ProposalEvolution {...props} />
            : active === "checks" ? <Checks path={path} number={item.number} detail={detail} hrefs={hrefs} groupId={searchParams.get("group")} />
              : <Conversation path={path} detail={detail} progress={progress} hrefs={hrefs} next={next} visiting={visiting} until={searchParams.get("until")} />}
    </section>
  );
}

function Actor({ name, avatarUrl }: { name: string | null; avatarUrl?: string | null }) {
  const label = name ?? "Shelter";
  const contents = <><PersonAvatar name={label} avatarUrl={avatarUrl} />{label}</>;
  const className = "inline-flex items-center gap-2 font-semibold";
  return name === null ? <span className={className}>{contents}</span> : (
    <a href={siteLinks.profile(name)} className={`${className} hover:underline`}>{contents}</a>
  );
}

function ConflictNotice({ path, detail, changeHref }: { path: string; detail: ProposalDetail; changeHref: string }) {
  const { proposal: item } = detail;
  const fromCli = item.source_kind === "anonymous";
  const fetch = fromCli ? `shl pr checkout ${item.number}` : `shl fetch -b ${shellWord(item.source_ref)}`;
  const edit = item.head_commit_id ? `\njj edit ${shellWord(commitRev(item.head_commit_id))}` : "";
  return (
    <Card className="border-destructive/65 bg-secondary">
      <strong>This proposal contains conflicts</strong>
      <p>Resolve the conflicts {subprojectSlug(path) ? <>in a clone of <code>{path}</code></> : "locally"} and push a new revision. <a href={changeHref} className="underline">Inspect the conflicted change</a>.</p>
      <Snippet prompt copyButton="text">{`${fetch}${fromCli ? "" : edit}\njj resolve\n${fromCli ? "shl pr" : `shl push -b ${shellWord(item.source_ref)}`}`}</Snippet>
    </Card>
  );
}

async function Conversation({ path, detail, progress, hrefs, next, visiting, until }: {
  path: string; detail: ProposalDetail; progress: ProposalReviewProgress; hrefs: TabHrefs; next?: ProposalGroup; visiting: boolean; until: string | null;
}) {
  const item = detail.proposal;
  const active = isActiveState(item.state);
  const [{ items: timeline, earlier, later, reviewers }, links, threads] = await Promise.all([
    proposalTimeline(path, item.number, until),
    proposalLinks(path, item.number),
    visiting ? null : proposalThreads(path, item.number, null),
  ]);
  const pendingCount = pendingCommentCount(threads);
  const people = new Set([item.author, ...timeline.flatMap((entry) => entry.actor ?? []), ...reviewers.map((reviewer) => reviewer.username)]);
  const avatars = new Map((await userAvatars([...people])).map((person) => [person.username, person.avatarUrl]));
  return (
    <div className={sideLayout}>
      <div className="flex min-w-0 flex-col gap-3.5">
        <Card className="gap-3 p-4">
          <div className="flex flex-wrap items-center gap-2"><Actor name={item.author} avatarUrl={avatars.get(item.author)} /><span className={caption}>opened <Time value={item.created_at} /></span></div>
          {detail.body ? <ProposalMarkdown path={path} head={item.head_commit_id} text={detail.body} /> : <p className={caption}>No description provided.</p>}
        </Card>
        <MergeStack path={path} detail={detail} hrefs={hrefs} />
        <div id="activity" className="flex min-w-0 scroll-m-20 flex-col gap-3.5">
          {earlier !== null && <Button size="sm" variant="secondary" className="self-start" render={<a href={`${withSearch(hrefs.conversation, new URLSearchParams({ until: earlier }))}#activity`} />}>Earlier activity</Button>}
          {timeline.map((entry, index) => <Activity key={`${entry.created_at}:${index}`} path={path} entry={entry} detail={detail} hrefs={hrefs} avatars={avatars} />)}
          {later && <Button size="sm" variant="secondary" className="self-start" render={<a href={`${hrefs.conversation}#activity`} />}>Latest activity</Button>}
        </div>
        <WithAccount otherwise={<SignInCard>Sign in to comment or review.</SignInCard>}>
          <Card className="p-4"><ProposalComposer path={path} detail={detail} progress={progress} pendingCount={pendingCount} /></Card>
        </WithAccount>
      </div>
      <aside className="grid min-w-0 gap-2.5" aria-label="Proposal information">
        <MergeStatus detail={detail} path={path} next={next} links={links} hrefs={hrefs} visiting={visiting} />
        <Card className={sidebar}>
          <h2 className="font-semibold">Reviewers</h2>
          {reviewers.length === 0 ? <p className={caption}>No reviews yet.</p> : reviewers.map((review) => {
            const group = detail.groups.find((entry) => entry.id === review.group_id);
            return <div key={`${review.username}:${review.group_id ?? ""}`} className="flex flex-wrap items-center justify-between gap-1.5"><Actor name={review.username} avatarUrl={avatars.get(review.username)} /><span className={caption}>{verdictLabels[review.state]}{group && <LiningFigures>{` · Group ${groupNumber(detail, group)}`}</LiningFigures>}</span></div>;
          })}
        </Card>
        {detail.issues.length > 0 && <Card className={sidebar}>
          <h2 className="font-semibold">Closes</h2>
          <ul className="grid gap-1.5">{detail.issues.map((issue) => <li key={issue.number}><a className="hover:underline" href={projectHref(rootPath(path), "/issues/[number]", { number: issue.number })}>#{issue.number} {issue.title}</a><span className={caption}> · {issue.state}</span></li>)}</ul>
        </Card>}
        <LinkedProposals path={path} number={item.number} links={links} editable={detail.can_edit && active} />
      </aside>
    </div>
  );
}

function MergeStack({ path, detail, hrefs }: { path: string; detail: ProposalDetail; hrefs: TabHrefs }) {
  const item = detail.proposal;
  const grouped = detail.groups.length > 1;
  const active = isActiveState(item.state);
  const edits = detail.can_edit && active;
  const cuts = new Set(unmergedGroups(detail).map((group) => group.boundary_change_id));
  const addable = detail.valid_cuts.filter((change) => !cuts.has(change));
  const addableSet = new Set(addable);
  return (
    <Card className="gap-0 overflow-hidden p-0">
      <div className="flex flex-wrap items-center justify-between gap-x-4 gap-y-1 px-4 py-3">
        <h2 className="font-semibold">{grouped ? `Merge stack · ${detail.groups.length} groups` : item.state === "merged" ? `Merged into ${item.to_bookmark}` : `Merges ${item.change_count ?? 0} ${plural(item.change_count ?? 0, "change")} into ${item.to_bookmark}`}</h2>
        <p className={caption}>Oldest first{detail.fork_commit_id && <> · based on {item.to_bookmark} <code>{shortId(detail.fork_commit_id)}</code></>}</p>
      </div>
      {detail.groups.length === 0 && <p className={`border-t p-4 ${caption}`}>No merge groups to show.</p>}
      {detail.groups.map((group, index) => {
        const label = `Group ${groupNumber(detail, group)}`;
        if (group.state === "merged") return (
          <a key={group.id} href={withSearch(hrefs.files, new URLSearchParams({ group: group.id }))} className="flex flex-wrap items-center gap-2 border-t px-4 py-3 hover:bg-secondary/60">
            <Badge tone="success" size="sm">✓ Merged</Badge><span className="font-semibold"><LiningFigures>{label}</LiningFigures></span>
            <span className={`ml-auto ${caption}`}>{group.change_ids.length} {plural(group.change_ids.length, "change")} landed{group.merged_by && ` by ${group.merged_by}`} · View diff ›</span>
          </a>
        );
        const commits = groupCommits(detail, group);
        return (
          <div key={group.id || index}>
            {(grouped || group.state === "draft") && <div className="flex flex-wrap items-center gap-2 border-t bg-secondary/60 px-4 py-2">
              {group.state === "draft" || group.gates?.draft ? <Badge size="sm" tone="warning">Draft</Badge> : group.gates?.is_next && <Badge size="sm" tone="success">Next to merge</Badge>}
              <h3 className="font-semibold"><LiningFigures>{label}</LiningFigures></h3>
              <span className={`ml-auto ${caption}`}>{group.approved_by.length > 0 && `Approved by ${group.approved_by.join(", ")} · `}{group.change_ids.length} {plural(group.change_ids.length, "change")}</span>
              {edits && item.state === "open" && group.id && <GroupReadiness path={path} number={item.number} id={group.id} draft={group.state === "draft"} />}
            </div>}
            {commits.map((commit) => {
              const id = commit.change_id;
              return <div key={commit.commit_id}>
                <a href={withSearch(hrefs.changes, new URLSearchParams({ change: id }))} className="flex items-center gap-x-2.5 gap-y-1 border-t px-4 py-2.5 hover:bg-secondary/60 max-sm:flex-wrap">
                  <span aria-hidden className="text-muted-foreground">{commit.conflicted ? "×" : "◇"}</span>
                  <code className="shrink-0 text-caption">{shortId(id)}</code>
                  <span className="min-w-0 flex-1 wrap-break-word">{commit.description || "(no description)"}</span>
                  <CommitSignature commit={commit} className="shrink-0 text-caption max-sm:order-last max-sm:basis-full max-sm:pl-6" />
                  {commit.conflicted && <Badge tone="danger" size="sm">Conflict</Badge>}
                </a>
                {edits && addableSet.has(id) && <CutPoint path={path} number={item.number} change={id} alternatives={[]} />}
              </div>;
            })}
            {group.boundary_change_id && (edits
              ? <CutPoint path={path} number={item.number} change={group.boundary_change_id} existing alternatives={addable} />
              : <p className={`border-t px-4 py-1 ${caption}`}>✂ Cut point after <code>{shortId(group.boundary_change_id)}</code></p>)}
          </div>
        );
      })}
      {detail.cut_issues.map(({ change_id, problem }) => <div key={change_id} className="border-t">
        <p className="px-4 py-2 text-caption text-warning">Cut after <code>{shortId(change_id)}</code> {cutProblems[problem]}.</p>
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

function Activity({ path, entry, detail, hrefs, avatars }: {
  path: string; entry: ProposalTimelineItem; detail: ProposalDetail; hrefs: TabHrefs; avatars: ReadonlyMap<string, string | null>;
}) {
  const actor = entry.actor ?? "Shelter";
  if (entry.comment || entry.review) {
    const review = entry.review;
    const group = review ? detail.groups.find((candidate) => candidate.id === review.group_id) : undefined;
    const body = entry.comment?.body ?? review?.body;
    return (
      <Card className="gap-2.5 p-4">
        <div className="flex flex-wrap items-center gap-2">
          <Actor name={entry.actor} avatarUrl={entry.actor ? avatars.get(entry.actor) : null} />
          {review && <Badge size="sm" tone={review.state === "approved" ? "success" : review.state === "changes_requested" ? "warning" : "neutral"}>{verdictLabels[review.state]}{group && <LiningFigures>{` Group ${groupNumber(detail, group)}`}</LiningFigures>}</Badge>}
          <span className={caption}><Time value={entry.created_at} />{review?.revision && ` · revision ${review.revision}`}</span>
        </div>
        {body && <ProposalMarkdown path={path} head={detail.proposal.head_commit_id} text={body} />}
        {review && review.comment_count > 0 && <a className={`${caption} hover:underline`} href={hrefs.files}>{review.comment_count} inline {plural(review.comment_count, "comment")}</a>}
      </Card>
    );
  }
  if (entry.revision?.trigger === "opened") return null;
  return (
    <p className={`flex flex-wrap items-center gap-x-2 px-4 ${caption}`}>
      <span className="rounded-full border bg-secondary px-1.5 py-0.5" aria-hidden>{entry.revision ? "↻" : "◇"}</span>
      <span>{actor} {entry.event ? eventLabels[entry.event.kind] : entry.revision ? `${revisionLabels[entry.revision.trigger]} ${entry.revision.version}` : ""}</span>
      <Time value={entry.created_at} />
      {entry.revision && entry.revision.version > 1 && <a className="underline" href={withSearch(hrefs.evolution, new URLSearchParams({ to: String(entry.revision.version) }))}>View interdiff</a>}
    </p>
  );
}

/** The ID of the heading of the merge status card. */
const MERGE_HEADING = "merge-status";

function MergeStatus({ detail, path, next, links, hrefs, visiting }: { detail: ProposalDetail; path: string; next?: ProposalGroup; links: ProposalLinks; hrefs: TabHrefs; visiting: boolean }) {
  const item = detail.proposal;
  const gates = next?.gates;
  const grouped = detail.groups.length > 1;
  const nextNumber = next ? groupNumber(detail, next) : null;
  // Merging the set refreshes this card while its dialog is open, so the key keeps the dialog
  // mounted whatever else the card shows by then.
  const mergeSet = <WithAccount key="merge-set"><MergeSetControls path={path} number={item.number} title={item.title} headingId={MERGE_HEADING}
    offered={item.state === "open" && links.outgoing.some((link) => link.kind === "depends_on" && link.state !== "merged")} /></WithAccount>;
  if (item.state === "merged") return (
    <Card className={sidebar}>
      <h2 id={MERGE_HEADING} tabIndex={-1} className="font-semibold text-success outline-none">✓ Merged into {item.to_bookmark}</h2>
      <p className={caption}>{item.change_count ?? 0} {plural(item.change_count ?? 0, "change")} landed{item.merged_at && <> · <Time value={item.merged_at} /></>}.</p>
      {item.head_commit_id && <a className="font-mono text-caption hover:underline" href={changeHref(path, item.head_commit_id)}>{shortId(item.head_commit_id)} ↗</a>}
      {mergeSet}
    </Card>
  );
  return (
    <Card className={sidebar}>
      <h2 id={MERGE_HEADING} tabIndex={-1} className="font-semibold outline-none">{item.state === "closed" ? "Proposal closed" : item.state === "draft" ? "Draft proposal" : gates?.mergeable ? "Ready to merge" : "Merge status"}{grouped && nextNumber && <LiningFigures>{` · Group ${nextNumber}`}</LiningFigures>}</h2>
      {gates ? (
        <ul className="grid gap-1.5 text-caption">
          {next.state === "draft" && <Gate pass={false}><LiningFigures>{`Group ${nextNumber} is a draft`}</LiningFigures></Gate>}
          <Gate pass={gates.checks.satisfied}>{CHECKS[gates.checks.status].label}</Gate>
          <Gate pass={gates.approvals.satisfied}>{gates.approvals.count}/{gates.approvals.required} required approvals{next.approved_by.length > 0 && ` · ${next.approved_by.join(", ")}`}</Gate>
          <Gate pass={gates.conflicts.conflicted_change_ids.length === 0}>{conflictsLabel(gates)}</Gate>
          <Gate pass={gates.signatures.unverified_change_ids.length === 0 && !gates.signatures.needs_rebase}><Signatures gates={gates} hrefs={hrefs} /></Gate>
          {!gates.complexity.satisfied && <Gate pass={false}>{COMPLEXITY}</Gate>}
          {!gates.dependencies.satisfied
            ? <Gate pass={false}><Blocking path={path} gate={gates.dependencies} canEdit={detail.can_edit} /></Gate>
            : (links.hidden.depends_on > 0 || links.outgoing.some((link) => link.kind === "depends_on")) && <Gate pass>All dependencies merged</Gate>}
        </ul>
      ) : <p className={caption}>{item.state === "closed" ? "Reopen it to resume review and merging." : "Merge gates are unavailable for this stack."}</p>}
      {gates && item.state === "open" && (visiting
        // Whether a user can merge shows with their page.
        ? <OutlineBar className="hidden h-7 w-full rounded-sm account:block" />
        : <MergeProposalControls path={path} detail={detail} />)}
      {mergeSet}
      {gates && !gates.role.satisfied && <p className={cn(caption, visiting && "account:hidden")}>Only {gates.role.required}s or users with a higher project role can merge.</p>}
      {gates && grouped && detail.groups.some((group) => group.state !== "merged" && group.id !== next.id) && <p className={caption}>Remaining groups rebase onto {item.to_bookmark}. The proposal stays open until all groups land.</p>}
    </Card>
  );
}

/** How many of the blocked changes the merge card names. */
const NAMED_CHANGES = 5;

/** Whether the changes have accepted signatures. When some block the merge, it links to them. */
function Signatures({ gates, hrefs }: { gates: MergeGates; hrefs: TabHrefs }) {
  const { satisfied, unverified_change_ids: changes } = gates.signatures;
  return (
    <div className="min-w-0">
      {signaturesLabel(gates)}
      {!satisfied && <ul className="mt-1 flex flex-wrap gap-x-2 gap-y-1">
        {changes.slice(0, NAMED_CHANGES).map((change) => <li key={change}><a className="underline" href={withSearch(hrefs.changes, new URLSearchParams({ change }))}><code>{shortId(change)}</code></a></li>)}
        {changes.length > NAMED_CHANGES && <li>and {changes.length - NAMED_CHANGES} more</li>}
      </ul>}
    </div>
  );
}

/** The unmerged dependencies that block a merge, each with the reason. */
function Blocking({ path, gate: { unmerged, hidden }, canEdit }: { path: string; gate: DependencyGate; canEdit: boolean }) {
  const count = unmerged.length + hidden;
  return (
    <div className="min-w-0">
      Waiting for {count} {plural(count, "dependency", "dependencies")} to merge
      <ul className="mt-1 grid gap-1">
        {unmerged.map((dependency) => (
          <li key={`${dependency.path}#${dependency.number}`} className="wrap-anywhere">
            <a className="underline" title={dependency.title} href={proposalHref(dependency.path, dependency.number)}>{proposalRef(path, dependency)}</a>
            {" "}{blockingReason(dependency, canEdit)}
          </li>
        ))}
        {hidden > 0 && <li>{hiddenProposals(hidden)} {hidden === 1 ? "hasn’t" : "haven’t"} merged.{canEdit && ` Remove the ${plural(hidden, "link")} if you don’t need ${hidden === 1 ? "it" : "them"}.`}</li>}
      </ul>
    </div>
  );
}

function blockingReason({ state, merged_groups: merged }: UnmergedDependency, canEdit: boolean): string {
  const landed = merged > 0 ? `${merged} ${plural(merged, "group")} merged` : null;
  if (state === "closed") {
    const closed = landed ? `was closed with only ${landed}` : "was closed without merging";
    return `${closed}. ${canEdit ? "Remove or replace the link." : "Its link must be removed or replaced."}`;
  }
  const waiting = state === "draft" ? "still a draft" : "still open";
  return landed ? `is partly merged: ${landed}, the rest is ${waiting}.` : `is ${waiting}.`;
}

async function Checks({ path, number, detail, hrefs, groupId }: {
  path: string; number: number; detail: ProposalDetail; hrefs: TabHrefs; groupId: string | null;
}) {
  const head = detail.proposal.head_commit_id;
  const group = detail.groups.find((entry) => entry.id === groupId)
    ?? detail.groups.find((entry) => entry.tip_commit_id === head);
  const scopeNumber = group ? groupNumber(detail, group) : null;
  const tip = group?.tip_commit_id ?? head;
  const unreadable = detail.proposal.gate_error !== null;
  const active = isActiveState(detail.proposal.state);
  const eligible = active && !unreadable && Boolean(group?.id) && group?.state !== "merged" && Boolean(group?.gates) && tip !== null;
  const check = tip ? await proposalCheck(path, number, tip) : null;
  const checksCaption = check?.wiki
    ? CHECKS.not_required.caption
    : group?.gates ? CHECKS[group.gates.checks.status].caption : "Checks are required to merge.";
  return (
    <section aria-label="Checks" className="grid min-w-0 gap-4">
      {detail.groups.length > 1 && <nav aria-label="Check scope" className="flex flex-wrap gap-2">
        {detail.groups.map((entry, index) => <a key={entry.id || index} aria-current={entry === group ? "page" : undefined}
          className={cn("rounded-md border px-2.5 py-1.5 text-label hover:bg-secondary", entry === group && "border-primary bg-secondary")}
          href={withSearch(hrefs.checks, new URLSearchParams({ group: entry.id }))}><LiningFigures>{`Group ${groupNumber(detail, entry)}`}</LiningFigures>{entry.state === "merged" ? " · Merged" : entry.gates?.is_next ? " · Next to merge" : entry.state === "draft" ? " · Draft" : ""}</a>)}
      </nav>}
      <div className={sideLayout}>
        <div className="flex min-w-0 flex-col gap-4">
          {tip && check ? <CiRunControls key={tip} path={path} number={number} commit={tip} group={group?.id ?? ""} scope={scopeNumber ? <LiningFigures>{`Group ${scopeNumber}`}</LiningFigures> : "Proposal tip"}
            wiki={check.wiki} enabled={check.enabled} notice={check.notice} canRun={check.canRun} eligible={eligible} run={check.run} systemRuns={check.systemRuns} privateInputs={check.privateInputs} />
            : <Card className="p-4">
              <h2 className="font-semibold">Sandbox check</h2>
              <p className={caption}>No check target: this group has no boundary commit.</p>
              <p className={caption}>{checksCaption}</p>
            </Card>}
          {tip && !check?.wiki && <ProposalNixImpact key={`nix-${tip}`} path={path} commit={tip} proposalNumber={number} />}
          {tip && !check?.wiki && <FlakeDependentsCard key={`dependents-${tip}`} path={path} rev={tip} />}
        </div>
        <Card className={sidebar}>
          <h2 className="font-semibold">Check target</h2>
          {tip ? <>
            <a className="font-mono text-caption break-all hover:underline" href={changeHref(path, tip)}>{tip}</a>
            <p className={caption}>{!group && !check?.wiki ? "Automatic checks target the exact proposal tip." : unreadable ? "The stack cannot be read, so this target may be stale." : checksCaption}</p>
          </> : <p className={caption}>No boundary commit available.</p>}
        </Card>
      </div>
    </section>
  );
}

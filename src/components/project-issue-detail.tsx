import { Fragment, type ReactNode } from "react";
import type { IssueDetail, IssuePerson } from "$/issues";
import { Markdown } from "@/components/markdown";
import { IssueCommentForm, IssueVote } from "@/components/project-issue-controls";
import { IssueCommentActions, IssueDetailActions, IssueDetailPicker } from "@/components/project-issue-detail-controls";
import { SearchArea } from "@/components/shell/command-palette";
import { BottomBar } from "@/components/shell/frame";
import { siteLinks } from "@/components/shell/links";
import { Avatar, AvatarFallback, AvatarImage } from "@/components/ui/avatar";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { projectHref } from "@/lib/project-route";
import { cn } from "@/lib/utils";

const absoluteDate = new Intl.DateTimeFormat("en", { dateStyle: "medium", timeZone: "UTC" });
const relativeDate = new Intl.RelativeTimeFormat("en", { numeric: "always" });
const ageUnits = [[604800, "week"], [86400, "day"], [3600, "hour"], [60, "minute"]] as const;

function IssueTime({ value, now }: { value: string; now: number }) {
  const date = new Date(value);
  const seconds = Math.max(0, Math.floor((now - date.getTime()) / 1000));
  const unit = ageUnits.find(([length]) => seconds >= length);
  return (
    <time dateTime={value} title={absoluteDate.format(date)}>
      {unit ? relativeDate.format(-Math.floor(seconds / unit[0]), unit[1]) : "just now"}
    </time>
  );
}

function PersonAvatar({ person, named = false, className }: { person: Pick<IssuePerson, "username" | "avatarUrl">; named?: boolean; className?: string }) {
  return (
    <Avatar size="sm" title={named ? person.username : undefined} aria-hidden={!named || undefined} className={className}>
      {person.avatarUrl && <AvatarImage src={person.avatarUrl} alt={named ? person.username : ""} />}
      <AvatarFallback aria-label={named ? person.username : undefined}>{person.username.slice(0, 1)}</AvatarFallback>
    </Avatar>
  );
}

const typeStyles = {
  bug: { label: "Bug", posted: "reported a bug", opened: "opened", body: "Additional context" },
  feature: { label: "Feature idea", posted: "suggested a feature", opened: "opened", body: "Additional context" },
  question: { label: "Question", posted: "asked a question", opened: "asked", body: "Question" },
  other: { label: null, posted: "opened an issue", opened: "opened", body: "Description" },
};

const fieldTitles: Record<string, string> = {
  "Problem to solve": "Problem",
  "Suggested change": "Proposed change",
  "What have you tried?": "What I tried",
};

export function ProjectIssueDetail({ path, detail }: { path: string; detail: IssueDetail }) {
  const now = Date.now();
  const { summary: issue, articleKind, canChangeState, answerId } = detail;
  const kind = articleKind === "bug" || articleKind === "feature" || articleKind === "question" ? articleKind : "other";
  const style = typeStyles[kind];
  const typeName = style.label ?? detail.typeName;
  const author = { username: issue.author, avatarUrl: detail.authorAvatar };
  const closed = detail.state === "closed";
  const labels = kind === "other" ? issue.labels : issue.labels.filter((label) => label.name !== kind);
  const shared = { path, number: issue.number, closed, canChangeState };
  const detailHref = projectHref(path, "/issues/[number]", { number: issue.number });
  const listHref = projectHref(path, "/issues");

  return (
    <>
      <SearchArea />
      <section aria-label={`Issue ${issue.number}`} className="flex min-w-0 flex-col gap-3.5 md:gap-5">
        <header className="flex min-w-0 flex-col gap-3">
          <a href={listHref} className="w-fit rounded-sm text-label font-bold text-muted-foreground focus-ring hover:text-foreground md:text-caption">
            <span className="md:hidden">‹ Issues</span><span className="max-md:hidden">← All issues</span>
          </a>
          <div className="flex min-w-0 items-center gap-4">
            <div className="max-md:hidden">
              <IssueVote path={path} item={issue} formKey="heading" className="[&_button]:h-[57px] [&_button]:w-[60px] [&_[data-slot=upvote-count]]:text-body [&_[data-slot=upvote-count]]:font-bold" />
            </div>
            <div className="flex min-w-0 flex-1 flex-col gap-2">
              <h1 className="wrap-break-word font-display text-[20px]/[28px] font-normal">
                {issue.title} <span className="ml-2.5 whitespace-nowrap text-muted-foreground max-md:hidden">#{issue.number}</span>
              </h1>
              <div className="flex flex-wrap items-center gap-x-2 gap-y-1 text-caption text-muted-foreground">
                <Badge size="sm" tone={closed && !answerId ? "neutral" : "success"} className="font-normal">
                  {answerId ? "Answered" : closed ? "Closed" : "Open"}
                </Badge>
                {typeName && <Badge size="sm" className="font-normal">{typeName}</Badge>}
                {labels.map(({ name }) => <Badge key={name} size="sm" className={cn("font-normal", kind === "feature" && "max-md:hidden")}>{name}</Badge>)}
                <span className="md:hidden">#{issue.number} · <a className="hover:underline" href={siteLinks.profile(issue.author)}>{issue.author}</a> · <IssueTime value={issue.createdAt} now={now} /></span>
                <span className="max-md:hidden">
                  {style.opened} <IssueTime value={issue.createdAt} now={now} /> by <a className="hover:underline" href={siteLinks.profile(issue.author)}>{issue.author}</a> · {issue.replies} {issue.replies === 1 ? "reply" : "replies"} · {issue.votes} {issue.votes === 1 ? "upvote" : "upvotes"}
                </span>
              </div>
            </div>
            <div className="max-md:hidden"><IssueDetailActions {...shared} /></div>
          </div>
        </header>

        <div className="grid min-w-0 items-start gap-y-3.5 md:grid-cols-[minmax(0,1fr)_clamp(230px,24vw,300px)] md:gap-x-4">
          <Card className="col-start-1 row-start-1 min-w-0 gap-0 overflow-hidden p-0">
            <div className="flex items-center gap-2.5 border-b bg-muted px-4 py-3 max-md:hidden">
              <PersonAvatar person={author} />
              <a href={siteLinks.profile(issue.author)} className="font-bold hover:underline">{issue.author}</a>
              <span className="text-caption text-muted-foreground">{style.posted} · <IssueTime value={issue.createdAt} now={now} /></span>
            </div>
            <IssueReport detail={detail} bodyLabel={style.body} />
          </Card>
          <IssueSidebar path={path} detail={detail} />
          <div id="discussion" className="col-start-1 row-start-3 flex min-w-0 scroll-m-20 flex-col gap-3.5 md:row-start-2" aria-label="Discussion">
            <IssueDiscussion path={path} detail={detail} now={now} />
            <IssueCommentForm {...shared} />
          </div>
        </div>
        <BottomBar>
          <IssueVote path={path} item={issue} formKey="mobile" className="[&_button]:h-[46px] [&_button]:w-[42px]" />
          <Button variant="secondary" className="flex-1" render={<a href={`${detailHref}#reply`} />}>Reply</Button>
          <IssueDetailActions {...shared} mobile />
        </BottomBar>
      </section>
    </>
  );
}

function IssueReport({ detail, bodyLabel }: { detail: IssueDetail; bodyLabel: string }) {
  const expected = detail.articleKind === "bug" ? detail.answers.find(({ label }) => label === "Expected behavior") : undefined;
  const actual = expected ? detail.answers.find(({ label }) => label === "Actual behavior") : undefined;
  const fields = detail.answers.flatMap(({ label, value }) => {
    if (actual && label === actual.label) return [];
    if (actual && label === expected?.label) return [{ label: "Expected vs. actual", value: `Expected: ${value}\n\nActual: ${actual.value}` }];
    return [{ label: fieldTitles[label] ?? label, value }];
  });
  if (detail.body) {
    const body = { label: bodyLabel, value: detail.body };
    if (detail.articleKind === "question") fields.unshift(body);
    else fields.push(body);
  }
  return fields.length ? (
    <div className="flex min-w-0 flex-col max-md:gap-2.5 max-md:px-3.5 max-md:py-3.5">
      {fields.map(({ label, value }, index) => (
        <div key={index} className="flex min-w-0 flex-col gap-1.5 md:px-4 md:py-3.5">
          {label === "Alternatives considered" ? (
            <>
              <details className="md:hidden">
                <summary className="list-none cursor-pointer text-caption font-bold text-accent hover:underline">Show alternatives considered ›</summary>
                <div className="pt-1.5"><IssueMarkdown text={value} /></div>
              </details>
              <div className="hidden flex-col gap-1.5 md:flex">
                <h2 className="text-caption font-bold text-muted-foreground uppercase">{label}</h2>
                <IssueMarkdown text={value} />
              </div>
            </>
          ) : (
            <>
              <h2 className="text-caption font-bold text-muted-foreground uppercase">{label}</h2>
              <IssueMarkdown text={value} />
            </>
          )}
        </div>
      ))}
    </div>
  ) : <p className="p-4 text-muted-foreground">No description provided.</p>;
}

function IssueSidebar({ path, detail }: { path: string; detail: IssueDetail }) {
  const { summary: issue, assignees, people, projectLabels, proposals, viewer } = detail;
  const linked = proposals.filter((item) => item.linked);
  const answer = detail.comments.find(({ id }) => id === detail.answerId);
  const participants = Array.from(new Map([{
    username: issue.author, avatarUrl: detail.authorAvatar,
  }, ...detail.comments.map(({ author, avatarUrl }) => ({ username: author, avatarUrl }))]
    .map((person) => [person.username, person] as const)).values());
  const assigneeChoices = people.map((person) => {
    const assignment = assignees.find(({ username }) => username === person.username);
    return {
      value: person.username, label: person.username, avatarUrl: person.avatarUrl,
      detail: assignment?.assignedBy ? `assigned by ${assignment.assignedBy}` : undefined,
      selected: Boolean(assignment),
    };
  });
  const labelChoices = projectLabels.map((label) => ({
    value: label.name, label: label.name, color: label.color, detail: `${label.openCount} open`, selected: label.linkedAt !== null,
  }));
  const proposalChoices = proposals.map((proposal) => ({
    value: String(proposal.number), label: proposal.title, detail: `#${proposal.number} · ${proposal.bookmark}`,
    selected: proposal.linked, state: proposal.state,
  }));
  const shared = { path, number: issue.number };
  const voted = issue.voted ? "You upvoted" : "Not upvoted";
  const rank = detail.rank === null ? null : `#${detail.rank} of ${detail.openCount}`;

  return (
    <aside aria-label="Issue details" className="col-start-1 row-start-2 grid min-w-0 gap-2.5 md:col-start-2 md:row-span-2 md:row-start-1">
      <Card size="sm" className="max-md:hidden">
        <h2 className="font-bold">Votes</h2>
        <div className="flex items-center gap-2.5 text-caption text-muted-foreground">
          <IssueVote path={path} item={issue} size="sm" formKey="sidebar" className="[&_button]:px-2.5" /> {voted}
        </div>
        <dl className="grid grid-cols-[1fr_auto] gap-y-1.5 text-caption text-muted-foreground">
          <dt>This week</dt><dd className="text-right font-bold text-foreground">+{detail.weekVotes}</dd>
          <dt>Rank among open issues</dt><dd className="text-right font-bold text-foreground">{rank ?? "—"}</dd>
        </dl>
      </Card>
      <div className="min-w-0 overflow-hidden max-md:divide-y max-md:rounded-md max-md:border max-md:bg-card md:grid md:gap-2.5">
        <SidebarBlock title="Assignees" mobileTitle="Assignee" control={<IssueDetailPicker {...shared} kind="assignee" items={assigneeChoices} viewer={viewer} />}>
          {assignees.length ? assignees.map((person) => (
            <div className="flex min-w-0 items-center gap-2" key={person.username}>
              <div className="max-md:hidden"><PersonAvatar person={person} className="size-[22px]" /></div><a href={siteLinks.profile(person.username)} className="hover:underline">{person.username}</a>
              {person.assignedBy && <span className="ml-auto text-muted-foreground max-md:hidden">assigned by {person.assignedBy}</span>}
            </div>
          )) : <span className="text-muted-foreground">Unassigned</span>}
        </SidebarBlock>
        <SidebarBlock title="Labels" control={<IssueDetailPicker {...shared} kind="label" items={labelChoices} />}>
          {issue.labels.length ? (
            <>
              <div className="flex flex-wrap gap-1.5 max-md:hidden">
                {issue.labels.map(({ name }) => <Badge key={name} size="sm" className="font-normal">{name}</Badge>)}
              </div>
              <span className="md:hidden">{issue.labels.map(({ name }) => name).join(", ")}</span>
            </>
          ) : <span className="text-muted-foreground">No labels yet</span>}
        </SidebarBlock>
        <SidebarBlock title="Linked proposals" mobileTitle="Linked proposal" multiline={detail.articleKind !== "feature"} control={<IssueDetailPicker {...shared} kind="proposal" items={proposalChoices} />} mobileHidden={Boolean(answer && !proposals.length)}>
          {linked.length ? linked.map((proposal) => (
            <div key={proposal.number} className="flex min-w-0 flex-col gap-1">
              <a href={projectHref(path, "/proposals/[number]", { number: proposal.number })} className="wrap-break-word font-bold hover:underline max-md:text-accent">
                {proposal.title}<span aria-hidden className="md:hidden"> ›</span>
              </a>
              <span className={cn("wrap-break-word text-muted-foreground", detail.articleKind === "feature" && "max-md:hidden")}>{proposal.bookmark} · {proposal.state === "merged" ? "Merged" : proposal.state === "draft" ? "Draft" : proposal.state === "closed" ? "Closed" : "Open"}</span>
            </div>
          )) : <span className="text-muted-foreground">No linked proposals yet.</span>}
        </SidebarBlock>
        {answer && (
          <SidebarBlock title="Answer" multiline mobileOnly>
            <a href={`#reply-${answer.id}`} className="line-clamp-2 font-bold hover:underline">{answer.body}</a>
            <span className="text-muted-foreground">by {answer.author}</span>
          </SidebarBlock>
        )}
      </div>
      <Card size="sm" className="max-md:hidden">
        <h2 className="font-bold">Participants</h2>
        <div className="flex flex-wrap items-center gap-1">
          {participants.slice(0, 5).map((person) => <PersonAvatar key={person.username} person={person} named />)}
          {participants.length > 5 && <span className="text-caption text-muted-foreground" title={participants.slice(5).map(({ username }) => username).join(", ")}>+{participants.length - 5}</span>}
        </div>
      </Card>
      {detail.articleKind !== "feature" && <p className="px-1 text-caption text-muted-foreground md:hidden"><span aria-hidden className="mr-1.5">▲</span> {voted} · +{detail.weekVotes} this week{rank && ` · ${rank} open issues`}</p>}
    </aside>
  );
}

function SidebarBlock({ title, mobileTitle, control, children, multiline, mobileOnly, mobileHidden }: {
  title: string; mobileTitle?: string; control?: ReactNode; children: ReactNode; multiline?: boolean; mobileOnly?: boolean; mobileHidden?: boolean;
}) {
  return (
    <Card size="sm" className={cn(
      "min-w-0 max-md:rounded-none max-md:border-0 max-md:bg-transparent max-md:px-3.5 max-md:py-2.5",
      !multiline && "max-md:flex-row max-md:items-start max-md:justify-between",
      mobileOnly && "md:hidden", mobileHidden && "max-md:hidden",
    )}>
      <div className="flex items-center justify-between gap-1.5">
        <h2 className="font-bold max-md:font-normal max-md:text-caption max-md:text-muted-foreground">
          {mobileTitle ? <><span className="max-md:hidden">{title}</span><span className="md:hidden">{mobileTitle}</span></> : title}
        </h2>
        {control}
      </div>
      <div className={cn("flex min-w-0 flex-col gap-1.5 text-caption", !multiline && "max-md:text-right max-md:font-bold")}>{children}</div>
    </Card>
  );
}

function IssueDiscussion({ path, detail, now }: { path: string; detail: IssueDetail; now: number }) {
  const { summary: issue, comments, answerId, canChangeState } = detail;
  const rows = comments.map((comment, index) => ({
    time: comment.createdAt,
    key: comment.id,
    node: (
      <Card id={`reply-${comment.id}`} size="sm" className={cn("group/reply scroll-m-20 gap-2 px-3.5 py-3 md:px-4 md:py-3.5", comment.id === answerId && "border-primary ring-1 ring-inset ring-primary/60")}>
        <div className="flex flex-wrap items-center gap-2">
          <div className="max-md:hidden"><PersonAvatar person={{ username: comment.author, avatarUrl: comment.avatarUrl }} /></div>
          <a href={siteLinks.profile(comment.author)} className="font-bold hover:underline">{comment.author}</a>
          {comment.isMaintainer && <Badge tone="accent" size="sm" className="font-normal">Maintainer</Badge>}
          {comment.id === answerId && <Badge tone="success" size="sm" className="font-normal">✓ Answer</Badge>}
          <span className="text-caption text-muted-foreground"><IssueTime value={comment.createdAt} now={now} /></span>
          <div className={cn("ml-auto", index !== comments.length - 1 && comment.id !== answerId && "opacity-0 group-focus-within/reply:opacity-100 group-hover/reply:opacity-100 max-md:opacity-100")}>
            <IssueCommentActions path={path} number={issue.number} commentId={comment.id} canMarkAnswer={canChangeState && detail.articleKind === "question"} answerId={answerId} />
          </div>
        </div>
        <IssueMarkdown text={comment.body} />
      </Card>
    ),
  }));
  const activity: { time: string; key: string; node: ReactNode }[] = [];
  for (const proposal of detail.proposals) {
    if (proposal.linkedAt) activity.push({
      key: `proposal-${proposal.number}`, time: proposal.linkedAt,
      node: <ActivityLine symbol="↗">Linked proposal <a className="hover:underline" href={projectHref(path, "/proposals/[number]", { number: proposal.number })}>“{proposal.title}”</a> · <IssueTime value={proposal.linkedAt} now={now} /></ActivityLine>,
    });
  }
  // Labels the issue was created with are part of the report, not later activity.
  for (const label of detail.projectLabels) {
    if (label.linkedAt && Date.parse(label.linkedAt) !== Date.parse(issue.createdAt)) activity.push({
      key: `label-${label.name}`, time: label.linkedAt,
      node: <div className={detail.articleKind === "feature" ? "max-md:hidden" : undefined}><ActivityLine symbol="#">Added the {label.name} label · <IssueTime value={label.linkedAt} now={now} /></ActivityLine></div>,
    });
  }
  if (issue.votes > 0) {
    activity.push({
      key: "votes", time: issue.createdAt,
      node: <ActivityLine symbol="▲">{issue.votes} {issue.votes === 1 ? "person upvoted" : "people upvoted"} {detail.articleKind === "question" ? "this question" : "this issue"}</ActivityLine>,
    });
  }
  const middle = rows.slice(1, -1);
  const canCollapse = middle.length > 0 && !middle.some(({ key }) => key === answerId);
  if (canCollapse) {
    rows.splice(1, middle.length, {
      key: "middle-replies", time: middle[0].time,
      node: <details className="group/replies flex flex-col">
        <summary className="list-none cursor-pointer rounded-lg bg-muted px-3 py-2 text-center text-caption font-bold text-foreground hover:bg-secondary-hover max-md:rounded-none max-md:bg-transparent max-md:px-0 max-md:text-left">
          <span className="group-open/replies:hidden">Show {middle.length} more {middle.length === 1 ? "reply" : "replies"}</span>
          <span className="hidden group-open/replies:inline">Hide {middle.length} {middle.length === 1 ? "reply" : "replies"}</span>
        </summary>
        <div className="mt-3.5 flex flex-col gap-3.5">{middle.map(({ key, node }) => <Fragment key={key}>{node}</Fragment>)}</div>
      </details>,
    });
  }
  return [...activity, ...rows].sort((a, b) => Date.parse(a.time) - Date.parse(b.time)).map(({ key, node }) => <Fragment key={key}>{node}</Fragment>);
}

function ActivityLine({ symbol, children }: { symbol: string; children: ReactNode }) {
  return (
    <div className="flex items-center gap-2.5 px-1 text-caption text-muted-foreground md:ps-4">
      <span aria-hidden className="grid size-6 shrink-0 place-items-center rounded-full border border-border bg-muted">{symbol}</span>
      <span>{children}</span>
    </div>
  );
}

const resolveLocal = (url: string) => url.startsWith("/") && !/^[/][\\/]/.test(url) ? url : null;

function IssueMarkdown({ text }: { text: string }) {
  return (
    <div className="text-label [&_[data-slot=typography-list]]:text-label [&_[data-slot=typography-p]]:text-label [&_[data-slot=typography-p]:not(:first-child)]:mt-2">
      <Markdown text={text} resolveLink={resolveLocal} resolveImage={resolveLocal} />
    </div>
  );
}

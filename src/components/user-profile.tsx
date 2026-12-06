import type { Profile, ProfileActivity, ProfileSection } from "$/profiles";
import { timeAgo } from "@/components/proposals/review-data";
import { siteLinks } from "@/components/shell/links";
import { SectionNav } from "@/components/shell/section-nav";
import { Avatar, AvatarFallback, AvatarImage } from "@/components/ui/avatar";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { projectHref } from "@/lib/project-route";

const joinedDate = new Intl.DateTimeFormat("en", { month: "long", year: "numeric", timeZone: "UTC" });
const caption = "text-caption text-muted-foreground";
const row = "focus-ring flex min-w-0 flex-col gap-[3px] p-3 hover:bg-secondary/60 md:flex-row md:items-center md:gap-3 md:px-3.5";
const states = { draft: "Draft", open: "Open", closed: "Closed", merged: "Merged" };
const verbs = {
  opened_issue: "Opened",
  opened_proposal: "Proposed",
  approved_proposal: "Approved",
  merged_proposal: "Merged",
};

export function UserProfile({ profile, section }: { profile: Profile; section: ProfileSection }) {
  const base = siteLinks.profile(profile.username);
  const name = profile.displayName || profile.username;
  const nav = [
    { id: "projects", label: "Projects", href: base, count: profile.projectCount, countLabel: "maintained projects" },
    { id: "proposals", label: "Proposals", href: `${base}?tab=proposals`, count: profile.proposalCount, countLabel: "authored proposals" },
    { id: "activity", label: "Activity", href: `${base}?tab=activity` },
  ];

  return (
    <section aria-labelledby="profile-name" className="grid min-w-0 items-start gap-3.5 md:grid-cols-[minmax(0,clamp(12rem,23vw,300px))_minmax(0,1fr)] md:gap-6">
      <aside className="flex min-w-0 flex-col gap-3">
        <div className="flex items-center gap-3.5 md:flex-col md:items-start md:gap-3">
          <Avatar aria-hidden className="size-16 md:size-24">
            {profile.avatarUrl && <AvatarImage src={profile.avatarUrl} alt="" />}
            <AvatarFallback className="font-display text-[28px]/9 font-normal md:text-title">{name[Symbol.iterator]().next().value}</AvatarFallback>
          </Avatar>
          <div className="min-w-0 md:grid md:gap-2">
            <h1 id="profile-name" className="wrap-anywhere font-display text-lead font-normal">{name}</h1>
            <p className="wrap-anywhere text-label text-muted-foreground">@{profile.username}</p>
          </div>
        </div>
        {profile.bio && <p className="wrap-anywhere whitespace-pre-line text-label">{profile.bio}</p>}
        <ul className="grid gap-3 text-caption">
          <li>{profile.signingKeys} signing {profile.signingKeys === 1 ? "key" : "keys"}</li>
          <li>Joined <time dateTime={profile.joinedAt}>{joinedDate.format(new Date(profile.joinedAt))}</time></li>
          <li>Maintains {profile.projectCount} {profile.projectCount === 1 ? "project" : "projects"}</li>
        </ul>
        {profile.isSelf && <Button render={<a href={siteLinks.settings} />} variant="secondary" size="sm" className="md:h-8 md:text-label">Edit profile</Button>}
      </aside>

      <div className="flex min-w-0 flex-col gap-3.5">
        <SectionNav
          label="Profile sections"
          items={nav}
          active={section}
          size="lg"
          plainCounts
          className="max-w-full self-start"
          listClassName="overflow-x-auto rounded-sm [scrollbar-width:none] md:rounded-md md:p-0.5"
          linkClassName="gap-1.5 px-3 text-label text-foreground max-md:data-active:font-bold md:h-7 md:px-2.5"
        />
        {section === "projects" && (
          <>
            <Card aria-label="Maintained projects" className="gap-0 overflow-hidden p-0">
              {profile.projects.length === 0 ? <Empty text="No maintained projects yet." /> : (
                <ul className="divide-y">
                  {profile.projects.map((project) => (
                    <li key={project.path}>
                      <a href={projectHref(project.path)} className={row}>
                        <div className="grid min-w-0 flex-1 gap-[3px]">
                          <div className="wrap-anywhere text-label font-bold">{project.path.replace("/", " / ")}</div>
                          {project.description && <p className="wrap-anywhere text-caption">{project.description}</p>}
                        </div>
                        <span className={caption}>
                          {project.openProposals > 0 && `${project.openProposals} open ${project.openProposals === 1 ? "proposal" : "proposals"} · `}
                          updated <RelativeTime value={project.updatedAt} />
                        </span>
                      </a>
                    </li>
                  ))}
                </ul>
              )}
            </Card>
            <Activity items={profile.activity} recent />
          </>
        )}
        {section === "proposals" && (
          <Card aria-label="Authored proposals" className="gap-0 overflow-hidden p-0">
            {profile.proposals.length === 0 ? <Empty text="No proposals yet." /> : (
              <ul className="divide-y">
                {profile.proposals.map((proposal) => (
                  <li key={`${proposal.path}#${proposal.number}`}>
                    <a href={projectHref(proposal.path, "/proposals/[number]", { number: proposal.number })} className={row}>
                      <div className="min-w-0 flex-1">
                        <p className="wrap-anywhere text-label font-bold">{proposal.title}</p>
                        <p className={`wrap-anywhere ${caption}`}>{proposal.path} #{proposal.number} · Updated <RelativeTime value={proposal.updatedAt} /></p>
                      </div>
                      <Badge size="sm" className="self-start md:self-auto">{states[proposal.state]}</Badge>
                    </a>
                  </li>
                ))}
              </ul>
            )}
          </Card>
        )}
        {section === "activity" && <Activity items={profile.activity} />}
      </div>
    </section>
  );
}

function Activity({ items, recent = false }: { items: ProfileActivity[]; recent?: boolean }) {
  return (
    <Card className="gap-2.5 p-3.5">
      <h2 className="text-label font-bold">{recent ? "Recent activity" : "Activity"}</h2>
      {items.length === 0 ? <p className={caption}>No activity yet.</p> : (
        <ul className="grid gap-2.5 text-caption">
          {items.map(({ id, kind, path, number, title, at }) => {
            const isIssue = kind === "opened_issue";
            return (
              <li key={id} className="wrap-anywhere">
                {verbs[kind]}{" "}
                <a className="focus-ring rounded-sm hover:underline" href={projectHref(path, isIssue ? "/issues/[number]" : "/proposals/[number]", { number })}>
                  {isIssue ? `#${number} ${title}` : `“${title}”`}
                </a>{" "}
                {kind === "merged_proposal" && <>into <a className="focus-ring rounded-sm hover:underline" href={projectHref(path)}>{path}</a>{" "}</>}
                · <RelativeTime value={at} />
              </li>
            );
          })}
        </ul>
      )}
    </Card>
  );
}

function RelativeTime({ value }: { value: string }) {
  return <time dateTime={value} title={value}>{timeAgo(value)}</time>;
}

function Empty({ text }: { text: string }) {
  return <p className={`p-4 ${caption}`}>{text}</p>;
}

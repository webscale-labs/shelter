import { SectionNav } from "@/components/shell/section-nav";

type IssueState = "open" | "closed";

/** The sorts every issue list offers, after any its own filters add. */
export const ISSUE_SORT_ITEMS = [
  { value: "votes", label: "Sort: Most votes" },
  { value: "newest", label: "Sort: Newest" },
  { value: "oldest", label: "Sort: Oldest" },
];

/** The Open and Closed tabs of an issue list, with their counts; `href` gives the first page of a state. */
export function IssueStateNav({ active, open, closed, href }: {
  active: IssueState; open: number; closed: number; href: (state: IssueState) => string;
}) {
  return (
    <SectionNav
      label="Issue state"
      size="lg"
      plainCounts
      className="max-sm:w-full"
      listClassName="max-sm:w-full"
      linkClassName="max-sm:grow max-sm:basis-0"
      active={active}
      items={[
        { id: "open", label: "Open", href: href("open"), count: open, countLabel: "open issues" },
        { id: "closed", label: "Closed", href: href("closed"), count: closed, countLabel: "closed issues" },
      ]}
    />
  );
}

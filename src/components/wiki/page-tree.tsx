"use client";

import * as React from "react";
import ArrowDown01Icon from "@hugeicons/core-free-icons/ArrowDown01Icon";
import { HugeiconsIcon } from "@hugeicons/react";

import { Button } from "@/components/ui/button";
import { wikiHref } from "@/lib/project-route";
import { cn } from "@/lib/utils";

import { useWikiFrame } from "./wiki-frame";

/** A page or a folder of the tree. */
export type TreeNode = {
  /** The path of the folder in the repository, or of the page's file. */
  key: string;
  label: string;
  /** The address of the page, or of the folder's page; `null` for a folder without one. */
  page: string | null;
  conflicted: boolean;
  /** What a folder holds; `null` for a page. */
  children: TreeNode[] | null;
};

const row = "flex min-w-0 flex-1 items-center rounded-sm px-2.5 py-1.5 text-start text-label focus-ring hover:bg-secondary/60 max-md:py-2.5";

/**
 * The pages of one version of a wiki, as links and folders that open in place. A folder with a page
 * of its own has a link to it beside the button. On a phone the tree is behind a button.
 */
export function PageTree({
  path,
  version,
  current,
  nodes,
  note,
}: {
  path: string;
  version: string;
  /** The address of the shown page. */
  current: string;
  nodes: TreeNode[];
  /** Said under the tree, such as that it is cut. */
  note: string | null;
}) {
  const frame = useWikiFrame();
  const id = React.useId();
  const shown = frame.treeShown(current);

  const page = (node: TreeNode, address: string, className?: string) => (
    <a
      href={wikiHref(path, version, address)}
      aria-current={address === current ? "page" : undefined}
      className={cn(row, "text-foreground", address === current && "bg-secondary font-semibold hover:bg-secondary", className)}
    >
      <span className="min-w-0 wrap-anywhere">{node.label}</span>
      {node.conflicted && <span className="ms-auto shrink-0 ps-2 text-caption font-normal text-conflict">conflict</span>}
    </a>
  );

  const list = (items: TreeNode[]) =>
    items.map((node) => {
      if (node.children === null) return <li key={node.key}>{page(node, node.page ?? "", "flex")}</li>;
      const open = frame.isOpen(node.key, current);
      const group = `${id}-${node.key}`;
      const chevron = (
        <HugeiconsIcon
          icon={ArrowDown01Icon}
          strokeWidth={2}
          aria-hidden
          className={cn("size-3.5 shrink-0 text-muted-foreground transition-[rotate] duration-fast ease-out motion-reduce:transition-none", !open && "-rotate-90")}
        />
      );
      const toggle = { "aria-expanded": open, "aria-controls": open ? group : undefined, onClick: () => frame.toggle(node.key, current) };
      return (
        <li key={node.key}>
          {node.page === null ? (
            <button type="button" className={cn(row, "w-full gap-1.5 ps-1.5 font-semibold text-foreground max-md:gap-3 max-md:ps-2.5")} {...toggle}>
              {chevron}
              <span className="min-w-0 wrap-anywhere">{node.label}</span>
            </button>
          ) : (
            <div className="flex min-w-0 items-stretch">
              <button
                type="button"
                aria-label={`Pages in ${node.label}`}
                className="flex w-5.5 shrink-0 items-center rounded-sm ps-1.5 focus-ring hover:bg-secondary/60 max-md:w-8 max-md:ps-2.5"
                {...toggle}
              >
                {chevron}
              </button>
              {page(node, node.page, "ps-1 font-semibold")}
            </div>
          )}
          {open && (
            <ul id={group} className="flex flex-col gap-0.5 ps-4 pt-0.5 max-md:ps-6.5">
              {list(node.children)}
            </ul>
          )}
        </li>
      );
    });

  return (
    <nav aria-label="Wiki pages" className="flex min-w-0 flex-col gap-2 md:min-h-0">
      <Button
        variant="secondary"
        className="w-full justify-between md:hidden"
        aria-expanded={shown}
        aria-controls={`${id}-tree`}
        onClick={() => frame.setTreeShown(!shown, current)}
      >
        Pages
        <HugeiconsIcon icon={ArrowDown01Icon} strokeWidth={2} aria-hidden className={cn("transition-[rotate] duration-fast ease-out motion-reduce:transition-none", shown && "rotate-180")} />
      </Button>
      {/* A little room on the sides keeps the focus rings whole where the list scrolls. */}
      <div id={`${id}-tree`} className={cn("min-w-0 md:-mx-1 md:min-h-0 md:overflow-y-auto md:px-1 md:pb-1", !shown && "max-md:hidden")}>
        <ul className="flex flex-col gap-0.5">{list(nodes)}</ul>
        {note !== null && <p className="px-2.5 pt-2 text-caption text-muted-foreground">{note}</p>}
      </div>
    </nav>
  );
}

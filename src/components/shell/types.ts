/** One link of a section nav. */
export type NavItem = {
  id: string;
  label: string;
  href: string;
  count?: number;
  /** What `count` counts, read after it by screen readers: "24 open issues". */
  countLabel?: string;
};

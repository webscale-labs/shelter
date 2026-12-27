"use client";

import * as React from "react";
import type { TackView } from "$/tack";
import { ClaimedSigner } from "@/components/ci/lock-diff";
import { Time } from "@/components/time";
import { Badge } from "@/components/ui/badge";
import { Card } from "@/components/ui/card";
import { otherHost } from "@/lib/flake";
import { shortId } from "@/lib/format";
import { changeHref, projectHref } from "@/lib/project-route";
import {
  type TackPin,
  tackInputs,
  tackPinDiagnostic,
  tackSourceLabel,
  tackUpstreamUrls,
} from "@/lib/tack";
import { cn } from "@/lib/utils";

const ALL_GROUPS = "__all__";
const UNGROUPED = "__ungrouped__";

/**
 * The Tack pinset's inputs, grouped by Tack group with interactive group filters and search for
 * large monorepos, plus direct links for inputs hosted on this Shelter server.
 */
export function TackInputsCard({ tack, title }: { tack: TackView; title: string }) {
  const pins = React.useMemo(() => tackInputs(tack), [tack]);
  const [selectedGroup, setSelectedGroup] = React.useState<string>(ALL_GROUPS);
  const [query, setQuery] = React.useState("");

  const { groupCounts, ungroupedCount } = React.useMemo(() => {
    const counts = new Map<string, number>();
    let ungrouped = 0;
    for (const pin of pins) {
      const group = pin.declared?.group;
      if (group) {
        counts.set(group, (counts.get(group) ?? 0) + 1);
      } else {
        ungrouped += 1;
      }
    }
    return {
      groupCounts: [...counts.entries()].sort(([a], [b]) => a.localeCompare(b)),
      ungroupedCount: ungrouped,
    };
  }, [pins]);

  const showGroupFilter = groupCounts.length >= 2 || (groupCounts.length === 1 && ungroupedCount > 0);
  const showSearch = pins.length > 12;

  const filtered = React.useMemo(() => {
    const needle = query.trim().toLowerCase();
    return pins.filter((pin) => {
      const group = pin.declared?.group ?? null;
      if (selectedGroup === UNGROUPED && group !== null) return false;
      if (selectedGroup !== ALL_GROUPS && selectedGroup !== UNGROUPED && group !== selectedGroup) return false;
      if (needle === "") return true;
      return (
        pin.name.toLowerCase().includes(needle) ||
        (group !== null && group.toLowerCase().includes(needle)) ||
        (pin.declared?.shelterProject?.toLowerCase().includes(needle) ?? false) ||
        tackSourceLabel(pin).toLowerCase().includes(needle)
      );
    });
  }, [pins, selectedGroup, query]);

  const ungrouped = filtered.filter((pin) => !pin.declared?.group);
  const grouped = new Map<string, TackPin[]>();
  for (const pin of filtered) {
    const group = pin.declared?.group;
    if (!group) continue;
    const list = grouped.get(group) ?? [];
    list.push(pin);
    grouped.set(group, list);
  }
  const groupEntries = [...grouped.entries()].sort(([a], [b]) => a.localeCompare(b));

  return (
    <Card className="min-w-0 gap-2">
      <div className="flex items-center gap-1.5">
        <h2 className="text-label font-bold text-foreground">{title}</h2>
        <span className="text-caption text-muted-foreground">({pins.length})</span>
        {tack.config?.recomposable && (
          <Badge tone="outline" size="sm">
            recomposable
          </Badge>
        )}
      </div>
      {showGroupFilter && (
        <div className="flex flex-wrap gap-1" role="group" aria-label="Filter Tack inputs by group">
          <GroupChip
            active={selectedGroup === ALL_GROUPS}
            onClick={() => setSelectedGroup(ALL_GROUPS)}
            label={`All (${pins.length})`}
          />
          {groupCounts.map(([group, count]) => (
            <GroupChip
              key={group}
              active={selectedGroup === group}
              onClick={() => setSelectedGroup(group)}
              label={`${group} (${count})`}
            />
          ))}
          {ungroupedCount > 0 && (
            <GroupChip
              active={selectedGroup === UNGROUPED}
              onClick={() => setSelectedGroup(UNGROUPED)}
              label={`ungrouped (${ungroupedCount})`}
            />
          )}
        </div>
      )}
      {showSearch && (
        <input
          type="search"
          value={query}
          onChange={(event) => setQuery(event.target.value)}
          placeholder="Filter pins…"
          aria-label="Filter Tack pins"
          className="h-7 w-full rounded-md border border-input bg-background px-2 text-caption text-foreground placeholder:text-muted-foreground focus-visible:outline-2 focus-visible:outline-ring"
        />
      )}
      {pins.length === 0 ? (
        <p className="text-caption text-muted-foreground">The Tack pinset declares no inputs.</p>
      ) : filtered.length === 0 ? (
        <p className="text-caption text-muted-foreground">No pins match this filter.</p>
      ) : (
        <div className="flex min-w-0 flex-col gap-2">
          {ungrouped.map((pin) => (
            <TackPinRow key={pin.name} pin={pin} />
          ))}
          {groupEntries.map(([group, items]) => (
            <div key={group} className="flex min-w-0 flex-col gap-1.5 border-t border-border pt-2">
              <span className="font-mono text-caption font-bold text-muted-foreground">{group}</span>
              {items.map((pin) => (
                <TackPinRow key={pin.name} pin={pin} />
              ))}
            </div>
          ))}
        </div>
      )}
    </Card>
  );
}

function GroupChip({ active, onClick, label }: { active: boolean; onClick: () => void; label: string }) {
  return (
    <button
      type="button"
      onClick={onClick}
      aria-pressed={active}
      className={cn(
        "rounded-md border px-1.5 py-0.5 font-mono text-[11px]/[16px] transition-colors",
        active
          ? "border-foreground bg-foreground text-background"
          : "border-border bg-card-muted text-muted-foreground hover:text-foreground",
      )}
    >
      {label}
    </button>
  );
}

function TackPinRow({ pin }: { pin: TackPin }) {
  const date = modifiedDate(pin.locked?.lastModified ?? null);
  const pinType = pin.declared?.pinType;
  const shelterProject = pin.declared?.shelterProject ?? null;
  const lockedRev = pin.locked?.rev ?? null;
  const upstream = shelterProject === null ? tackUpstreamUrls(pin.locked) : { repoUrl: null, revUrl: null };
  const host = otherHost(pin.locked?.kind ?? null, pin.locked?.host);
  const diag = tackPinDiagnostic(pin);
  return (
    <div className="flex min-w-0 items-center gap-1.5">
      <div className="flex min-w-0 flex-col gap-px text-caption leading-4">
        <span className="flex flex-wrap items-center gap-1 font-mono font-bold text-foreground">
          {shelterProject !== null ? (
            <a href={projectHref(shelterProject)} className="hover:underline">
              {pin.name}
            </a>
          ) : upstream.repoUrl !== null ? (
            <a href={upstream.repoUrl} target="_blank" rel="noreferrer" className="hover:underline">
              {pin.name}
            </a>
          ) : (
            pin.name
          )}
          {shelterProject !== null && (
            <Badge tone="outline" size="sm" title={`Hosted on this Shelter server: ${shelterProject}`}>
              shelter
            </Badge>
          )}
          {host !== null && (
            <Badge tone="warning" size="sm" title={`.tack/pins.lock.json fetches this input from ${host}`}>
              {host}
            </Badge>
          )}
          {pinType && pinType !== "flake" && (
            <Badge tone="outline" size="sm">
              {pinType}
            </Badge>
          )}
          {pin.declared?.frozen && (
            <Badge tone="warning" size="sm" title={`frozen: ${pin.declared.frozen}`}>
              frozen
            </Badge>
          )}
          {diag.unlocked && (
            <Badge tone="warning" size="sm" title="Declared in .tack/pins.toml with no entry in .tack/pins.lock.json">
              unlocked
            </Badge>
          )}
          {diag.frozenMismatch && (
            <Badge tone="danger" size="sm" title="Locked revision does not match the frozen revision in pins.toml">
              frozen drift
            </Badge>
          )}
          {pin.locked?.claimedSigner && <ClaimedSigner name={pin.locked.claimedSigner} />}
          {pin.locked?.patched && (
            <Badge tone="outline" size="sm">
              patched
            </Badge>
          )}
        </span>
        {shelterProject !== null ? (
          <span className="truncate font-mono text-muted-foreground">
            <a href={projectHref(shelterProject)} className="hover:text-foreground hover:underline">
              {shelterProject}
            </a>
            {lockedRev && (
              <>
                {" @ "}
                <a href={changeHref(shelterProject, lockedRev)} className="hover:text-foreground hover:underline">
                  {shortId(lockedRev)}
                </a>
              </>
            )}
          </span>
        ) : (
          <span className="truncate font-mono text-muted-foreground" title={tackSourceLabel(pin)}>
            {upstream.repoUrl ? (
              <a href={upstream.repoUrl} target="_blank" rel="noreferrer" className="hover:text-foreground hover:underline">
                {tackSourceLabel(pin)}
              </a>
            ) : (
              tackSourceLabel(pin)
            )}
            {lockedRev && (
              <>
                {" @ "}
                {upstream.revUrl ? (
                  <a href={upstream.revUrl} target="_blank" rel="noreferrer" className="hover:text-foreground hover:underline">
                    {shortId(lockedRev)}
                  </a>
                ) : (
                  shortId(lockedRev)
                )}
              </>
            )}
          </span>
        )}
      </div>
      <div className="flex-1" />
      {date && (
        <span className="shrink-0 text-caption text-muted-foreground">
          <Time value={date.toISOString()} />
        </span>
      )}
    </div>
  );
}

function modifiedDate(seconds: number | null): Date | null {
  if (seconds === null || seconds <= 0 || seconds > 8_640_000_000_000) return null;
  const date = new Date(seconds * 1000);
  return Number.isNaN(date.getTime()) ? null : date;
}

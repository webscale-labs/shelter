"use client";

import * as React from "react";
import XIcon from "@hugeicons/core-free-icons/Cancel01Icon";
import { HugeiconsIcon } from "@hugeicons/react";
import { type ListItem, type ListView, useField } from "@treatjs/react";
import { FieldIssues } from "@/components/field-issues";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { scopedNumber } from "@/lib/project-route";

/** The issues a proposal closes: the form's list of issue numbers, with an input that adds one. */
export function ClosesField({ list, initial = [] }: { list: ListView<number, number>; initial?: readonly number[] }) {
  // The list submits the numbers; this mirrors them in order, so a number's position names its item.
  const [closes, setCloses] = React.useState<readonly number[]>(initial);
  const [issue, setIssue] = React.useState("");
  const [issueError, setIssueError] = React.useState<string | null>(null);
  const inputId = React.useId();

  function add() {
    const number = scopedNumber(issue.trim().replace(/^#/, ""));
    if (number === null) {
      setIssueError("Enter an issue number, like 139.");
      return;
    }
    setIssueError(null);
    setIssue("");
    if (closes.includes(number)) return;
    list.append(number);
    setCloses([...closes, number]);
  }

  function remove(number: number) {
    const index = closes.indexOf(number);
    list.remove(list.items[index].key);
    setCloses(closes.filter((value) => value !== number));
  }

  return (
    <div className="flex flex-col gap-1.5">
      {list.items.map((item) => <HiddenIssue key={item.key} item={item} />)}
      <Label htmlFor={inputId}>Closes</Label>
      <div className="flex flex-wrap items-center gap-1.5">
        {closes.map((number) => (
          <Badge key={number} size="sm" className="gap-1">
            #{number}
            <button type="button" aria-label={`Remove issue ${number}`} onClick={() => remove(number)} className="text-muted-foreground hover:text-foreground">
              <HugeiconsIcon icon={XIcon} strokeWidth={2} className="size-3" />
            </button>
          </Badge>
        ))}
        <span className="flex items-center gap-1.5">
          <Input
            id={inputId}
            value={issue}
            onChange={(event) => { setIssue(event.target.value); setIssueError(null); }}
            onKeyDown={(event) => { if (event.key === "Enter") { event.preventDefault(); add(); } }}
            placeholder="#139"
            inputMode="numeric"
            aria-label="Issue number to close"
            aria-invalid={issueError ? true : undefined}
            className="h-7 w-24"
          />
          <Button type="button" size="sm" variant="ghost" className="text-caption font-bold" onClick={() => add()}>+ Add issue</Button>
        </span>
      </div>
      {issueError && <p role="alert" className="text-caption text-destructive">{issueError}</p>}
      <FieldIssues field={list} />
      <p className="text-caption text-muted-foreground">The issues close when the proposal's final group merges.</p>
    </div>
  );
}

function HiddenIssue({ item }: { item: ListItem<number, number> }) {
  const field = useField(item.fields);
  return <input {...field.input({ type: "hidden" })} />;
}

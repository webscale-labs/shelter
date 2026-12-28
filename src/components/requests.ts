"use client";

import * as React from "react";
import { TreatServerError } from "@treatjs/client";

import { errorMessage } from "@/components/problem";

/**
 * What `read` answers: `undefined` until it has, or why it failed. When one of `inputs` changes, the
 * answer to the ones before is dropped. It stays until the next one is there on `reload`, when one of
 * `refreshOn` changes, and when `pollMs` gives a number for it: then `read` is asked again that many
 * milliseconds later, also after a failure, unless the server refused.
 */
export function useLoad<T>(
  read: () => Promise<T>,
  inputs: React.DependencyList,
  { pollMs, refreshOn = [] }: { pollMs?: (data: T) => number | null; refreshOn?: React.DependencyList } = {},
) {
  const [answer, setAnswer] = React.useState<{ data?: T; failure: unknown }>({ failure: null });
  const [asked, setAsked] = React.useState(inputs);
  const [round, setRound] = React.useState(0);
  if (inputs.some((input, index) => !Object.is(input, asked[index]))) {
    setAsked(inputs);
    setAnswer({ failure: null });
  }

  React.useEffect(() => {
    let active = true;
    read().then(
      (data) => active && setAnswer({ data, failure: null }),
      (failure: unknown) => active && setAnswer(({ data }) => ({ data, failure })),
    );
    return () => {
      active = false;
    };
  }, [...inputs, ...refreshOn, round]);

  const { data, failure } = answer;
  React.useEffect(() => {
    const refused = failure instanceof TreatServerError && failure.status < 500;
    const wait = data === undefined || refused ? null : (pollMs?.(data) ?? null);
    if (wait === null) return;
    const timer = window.setTimeout(() => setRound((count) => count + 1), wait);
    return () => window.clearTimeout(timer);
  }, [answer]);

  const reload = React.useCallback(() => {
    setAnswer(({ data }) => ({ data, failure: null }));
    setRound((count) => count + 1);
  }, []);
  const setData = React.useCallback((data: T) => setAnswer({ data, failure: null }), []);

  return { data, error: failure === null ? null : errorMessage(failure), reload, setData };
}

/**
 * The calls that the buttons of a component make: the keys of the `running` ones, and why the last one
 * failed, until the next one starts.
 */
export function useTask() {
  const [running, setRunning] = React.useState<ReadonlySet<string>>(new Set());
  const [error, setError] = React.useState<string | null>(null);

  async function run(task: () => Promise<void>, key = "") {
    setRunning((keys) => new Set(keys).add(key));
    setError(null);
    try {
      await task();
    } catch (failure) {
      setError(errorMessage(failure));
    } finally {
      setRunning((keys) => new Set([...keys].filter((other) => other !== key)));
    }
  }

  return { busy: running.size > 0, running, error, run, clearError: () => setError(null) };
}

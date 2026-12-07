"use client";

import { Agentation } from "agentation";
import type { ReactNode } from "react";

import { SkulletProvider } from "@/components/ui/skeleton";
import { Toaster } from "@/components/ui/sonner";
import { ThemeProvider } from "@/components/ui/theme-switcher";
import { TooltipProvider } from "@/components/ui/tooltip";

/* `SkulletProvider` sends the script that measures server-rendered skeletons once per page. */
export function AppProviders({ children }: { children: ReactNode }) {
  return (
    <ThemeProvider>
      <TooltipProvider>
        <SkulletProvider>{children}</SkulletProvider>
        <Toaster />
        {import.meta.env.DEV && <Agentation endpoint="http://localhost:4747" />}
      </TooltipProvider>
    </ThemeProvider>
  );
}

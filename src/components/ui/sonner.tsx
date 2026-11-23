"use client"

import * as React from "react"
import Loading03Icon from "@hugeicons/core-free-icons/Loading03Icon"
import { HugeiconsIcon } from "@hugeicons/react"
import { Toaster as Sonner, type ToasterProps } from "sonner"

import { cn } from "@/lib/utils"

/*
 * Sonner injects unlayered CSS, so overrides go through its CSS variables
 * or need `!` to beat it.
 *
 * Status toasts carry their tone like Alert: a 3px bar, the icon colour, a
 * faint tint and a tinted border. Text stays plum. The bar hangs off the
 * always-rendered content node because Sonner uses the toast's own
 * pseudo-elements for swipe and hover areas.
 */
const statusToast = "ps-[25px]!"

/*
 * Status icons use HugeIcons geometry. Success pops in and draws its tick as in Checkbox. The
 * others fade in with one gesture each. Info hops, warning tilts, and error shakes.
 *
 * Keyframes replay on every mount. A new toast is still sliding in when its icon mounts, so the
 * icon waits `--delay-toast-icon`. A settling promise toast is already in place and mounts its
 * icon fresh, so it starts at once. The span keeps the svg from matching Sonner's
 * `[data-icon]>svg` promise fade.
 */
const successIn =
  "[animation:dogwoman-pop-in_var(--duration-base)_var(--ease-out)_var(--toast-icon-delay)_both]"

const tickDraw =
  "[stroke-dasharray:1] [animation:dogwoman-draw_var(--duration-draw)_var(--ease-out)_calc(var(--toast-icon-delay)+var(--delay-draw))_both]"

const infoIn =
  "[animation:dogwoman-fade-in_var(--duration-base)_var(--ease-out)_var(--toast-icon-delay)_both,dogwoman-hop_var(--duration-gesture)_var(--ease-out)_var(--toast-icon-delay)]"

/* The triangle rocks on its base. */
const warningIn =
  "origin-[50%_85%] [animation:dogwoman-fade-in_var(--duration-base)_var(--ease-out)_var(--toast-icon-delay)_both,dogwoman-tilt_var(--duration-gesture)_var(--ease-out)_var(--toast-icon-delay)]"

const errorIn =
  "[--shake-distance:1.5px] [animation:dogwoman-fade-in_var(--duration-base)_var(--ease-out)_var(--toast-icon-delay)_both,dogwoman-shake_var(--duration-gesture)_var(--ease-out)_var(--toast-icon-delay)]"

function ToastIcon({ className, children }: { className?: string; children: React.ReactNode }) {
  return (
    <span
      data-slot="toast-icon"
      className={cn(
        "inline-flex size-4 [--toast-icon-delay:var(--delay-toast-icon)] in-data-[promise=true]:[--toast-icon-delay:0ms]",
        className
      )}
    >
      {children}
    </span>
  )
}

function ToastIconSvg({ className, children }: { className?: string; children: React.ReactNode }) {
  return (
    <svg
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      strokeWidth={2}
      strokeLinecap="round"
      strokeLinejoin="round"
      aria-hidden
      className={cn("size-4", className)}
    >
      {children}
    </svg>
  )
}

const statusIcons = {
  success: (
    <ToastIcon className="text-success">
      <ToastIconSvg className={successIn}>
        <circle cx="12" cy="12" r="10" />
        <path d="M8 12.5L10.5 15L16 9" pathLength={1} className={tickDraw} />
      </ToastIconSvg>
    </ToastIcon>
  ),
  info: (
    <ToastIcon className="text-primary">
      <ToastIconSvg className={infoIn}>
        <circle cx="12" cy="12" r="10" />
        <path d="M12 16V12" />
        <path d="M12.125 8.25H12M12.25 8.25C12.25 8.11193 12.1381 8 12 8C11.8619 8 11.75 8.11193 11.75 8.25C11.75 8.38807 11.8619 8.5 12 8.5C12.1381 8.5 12.25 8.38807 12.25 8.25Z" />
      </ToastIconSvg>
    </ToastIcon>
  ),
  warning: (
    <ToastIcon className="text-warning">
      <ToastIconSvg className={warningIn}>
        <path d="M13.9248 21H10.0752C5.44476 21 3.12955 21 2.27636 19.4939C1.42317 17.9879 2.60736 15.9914 4.97574 11.9985L6.90057 8.75333C9.17559 4.91778 10.3131 3 12 3C13.6869 3 14.8244 4.91777 17.0994 8.75332L19.0243 11.9985C21.3926 15.9914 22.5768 17.9879 21.7236 19.4939C20.8704 21 18.5552 21 13.9248 21Z" />
        <path d="M12 9V13" />
        <path d="M12.125 16.75H12M12.25 16.75C12.25 16.8881 12.1381 17 12 17C11.8619 17 11.75 16.8881 11.75 16.75C11.75 16.6119 11.8619 16.5 12 16.5C12.1381 16.5 12.25 16.6119 12.25 16.75Z" />
      </ToastIconSvg>
    </ToastIcon>
  ),
  error: (
    <ToastIcon className="text-destructive">
      <ToastIconSvg className={errorIn}>
        <circle cx="12" cy="12" r="10" />
        <path d="M12 8V12" />
        <path d="M12.125 15.75H12M12.25 15.75C12.25 15.8881 12.1381 16 12 16C11.8619 16 11.75 15.8881 11.75 15.75C11.75 15.6119 11.8619 15.5 12 15.5C12.1381 15.5 12.25 15.6119 12.25 15.75Z" />
      </ToastIconSvg>
    </ToastIcon>
  ),
}

function Toaster({ className, style, toastOptions, ...props }: ToasterProps) {
  return (
    <Sonner
      theme="light"
      className={cn("toaster group font-sans!", className)}
      icons={{
        ...statusIcons,
        loading: (
          <HugeiconsIcon icon={Loading03Icon} strokeWidth={2} className="size-4 animate-spin text-muted-foreground" />
        ),
      }}
      style={
        {
          "--normal-bg": "var(--popover)",
          "--normal-text": "var(--popover-foreground)",
          "--normal-border": "var(--border)",
          "--border-radius": "var(--radius)",
          "--toast-icon-margin-start": "0px",
          "--toast-icon-margin-end": "0px",
          "--toast-svg-margin-start": "0px",
          "--toast-svg-margin-end": "0px",
          ...style,
        } as React.CSSProperties
      }
      toastOptions={{
        ...toastOptions,
        classNames: {
          toast: "gap-2.5! px-3! py-2.5! font-sans! text-label! shadow-floating!",
          content:
            cn(
              "before:absolute before:inset-y-2.5 before:start-3 before:w-[3px] before:rounded-full before:bg-(--toast-tone)",

              // The bar draws down from the top as the toast lands, like Alert's.
              "before:origin-top before:[animation:dogwoman-grow-y_var(--duration-draw)_var(--ease-out)_var(--delay-toast-icon)_both]",
              "motion-reduce:before:animate-none"
            ),
          success: cn(
            statusToast,
            "[--toast-tone:var(--success)]",
            "[--normal-bg:color-mix(in_oklab,var(--success)_7%,var(--popover))]",
            "[--normal-border:color-mix(in_oklab,var(--success)_35%,var(--border))]"
          ),
          info: cn(
            statusToast,
            "[--toast-tone:var(--primary)]",
            "[--normal-bg:color-mix(in_oklab,var(--primary)_5%,var(--popover))]",
            "[--normal-border:color-mix(in_oklab,var(--primary)_25%,var(--border))]"
          ),
          warning: cn(
            statusToast,
            "[--toast-tone:var(--warning)]",
            "[--normal-bg:color-mix(in_oklab,var(--warning)_10%,var(--popover))]",
            "[--normal-border:color-mix(in_oklab,var(--warning)_45%,var(--border))]"
          ),
          error: cn(
            statusToast,
            "[--toast-tone:var(--destructive)]",
            "[--normal-bg:color-mix(in_oklab,var(--destructive)_7%,var(--popover))]",
            "[--normal-border:color-mix(in_oklab,var(--destructive)_35%,var(--border))]"
          ),
          title: "text-label! font-bold!",
          description: "text-caption! text-muted-foreground!",
          actionButton:
            "h-6! rounded-sm! bg-primary! px-2! font-sans! text-caption! text-primary-foreground! hover:bg-primary-hover!",
          cancelButton: "h-6! rounded-sm! bg-secondary! px-2! font-sans! text-caption! text-secondary-foreground!",
          closeButton: "border-border! bg-popover! text-foreground! hover:bg-secondary!",
          ...toastOptions?.classNames,
        },
      }}
      {...props}
    />
  )
}

export { Toaster }

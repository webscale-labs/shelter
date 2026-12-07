"use client"

import * as React from "react"
import Moon02Icon from "@hugeicons/core-free-icons/Moon02Icon"
import Sun03Icon from "@hugeicons/core-free-icons/Sun03Icon"
import { HugeiconsIcon } from "@hugeicons/react"
import { flushSync } from "react-dom"

import { Button } from "@/components/ui/button"
import { cn, durationMs } from "@/lib/utils"

type Theme = "light" | "dark"

type ThemeContextValue = {
  theme: Theme
  override: Theme | null
  systemTheme: Theme
  mounted: boolean
  toggleTheme: () => void
  /** Stores `preference` as the override, or follows the system with `null`. */
  setPreference: (preference: Theme | null) => void
}

const ThemeContext = React.createContext<ThemeContextValue | null>(null)

function readStoredOverride(): Theme | null {
  if (typeof window === "undefined") return null
  try {
    const stored = window.localStorage.getItem("dogwoman-theme")
    return stored === "light" || stored === "dark" ? stored : null
  } catch (error) {
    if (!(error instanceof DOMException && error.name === "SecurityError")) throw error
    return null
  }
}

function readSystemTheme(): Theme {
  if (typeof window === "undefined") return "light"
  return window.matchMedia("(prefers-color-scheme: dark)").matches ? "dark" : "light"
}

const useIsomorphicLayoutEffect =
  typeof window !== "undefined" ? React.useLayoutEffect : React.useEffect

function ThemeProvider({ children }: { children: React.ReactNode }) {
  const [mounted, setMounted] = React.useState(false)
  const [override, setOverride] = React.useState<Theme | null>(null)
  const [systemTheme, setSystemTheme] = React.useState<Theme>("light")
  const theme = override ?? systemTheme
  const changingTimer = React.useRef(0)

  // Sync client preference after hydration without mismatching SSR markup.
  useIsomorphicLayoutEffect(() => {
    setOverride(readStoredOverride())
    setSystemTheme(readSystemTheme())
    setMounted(true)
  }, [])

  /*
   * Child layout measurements use the selected palette. A change after the first render also
   * sets `data-theme-changing` while the colors fade, so text switches instead of fading.
   */
  React.useInsertionEffect(() => {
    if (!mounted) return
    const root = document.documentElement
    if (root.dataset.theme === theme) return
    root.dataset.theme = theme
    if (!("themeReady" in root.dataset)) return
    root.dataset.themeChanging = ""
    window.clearTimeout(changingTimer.current)
    changingTimer.current = window.setTimeout(() => {
      delete root.dataset.themeChanging
    }, 2 * durationMs("slow"))
  }, [mounted, theme])

  React.useEffect(
    () => () => {
      window.clearTimeout(changingTimer.current)
      delete document.documentElement.dataset.themeChanging
    },
    []
  )

  React.useEffect(() => {
    const root = document.documentElement
    const frame = requestAnimationFrame(() => {
      root.dataset.themeReady = ""
    })
    return () => {
      cancelAnimationFrame(frame)
      delete root.dataset.themeReady
    }
  }, [])

  React.useEffect(() => {
    const preference = window.matchMedia("(prefers-color-scheme: dark)")
    const handleChange = (event: MediaQueryListEvent) =>
      setSystemTheme(event.matches ? "dark" : "light")
    setSystemTheme(preference.matches ? "dark" : "light")
    preference.addEventListener("change", handleChange)
    return () => preference.removeEventListener("change", handleChange)
  }, [])

  function setPreference(nextOverride: Theme | null) {
    try {
      if (nextOverride === null) window.localStorage.removeItem("dogwoman-theme")
      else window.localStorage.setItem("dogwoman-theme", nextOverride)
    } catch (error) {
      if (
        !(
          error instanceof DOMException &&
          (error.name === "SecurityError" || error.name === "QuotaExceededError")
        )
      ) {
        throw error
      }
    }
    flushSync(() => {
      setSystemTheme(readSystemTheme())
      setOverride(nextOverride)
    })
  }

  function toggleTheme() {
    setPreference(override === null ? (theme === "light" ? "dark" : "light") : null)
  }

  return (
    <ThemeContext value={{ theme, override, systemTheme, mounted, toggleTheme, setPreference }}>
      {children}
    </ThemeContext>
  )
}

function useTheme() {
  const context = React.useContext(ThemeContext)
  if (!context) throw new Error("ThemeSwitcher must be rendered inside ThemeProvider")
  return context
}

function ThemeSwitcher({
  className,
  variant = "ghost",
  size = "icon",
  type = "button",
  disabled,
  onClick,
  "aria-label": ariaLabel,
  ...props
}: Omit<
  React.ComponentProps<typeof Button>,
  "children" | "size" | "aria-pressed" | "aria-disabled"
> & {
  size?: "icon-sm" | "icon" | "icon-lg"
}) {
  const { theme, override, systemTheme, mounted, toggleTheme } = useTheme()
  const action =
    override === null
      ? `Use ${theme === "light" ? "dark" : "light"} theme`
      : `Use system theme (${systemTheme})`

  return (
    <Button
      {...props}
      data-slot="theme-switcher"
      data-theme={mounted ? theme : undefined}
      data-theme-source={override === null ? "system" : "override"}
      variant={variant}
      size={size}
      type={type}
      disabled={disabled}
      aria-label={ariaLabel ?? "Override system theme"}
      aria-description={
        mounted
          ? `${theme === "dark" ? "Dark" : "Light"} theme. ${override === null ? "Following system preference." : "Manual override."} ${action}.`
          : undefined
      }
      aria-pressed={override !== null}
      aria-disabled={disabled || undefined}
      title={mounted ? action : "Toggle theme"}
      className={cn("group/theme-switcher", className)}
      onClick={(event) => {
        onClick?.(event)
        if (!event.defaultPrevented && !disabled) toggleTheme()
      }}
    >
      <span data-slot="theme-icon" aria-hidden className="grid">
        <HugeiconsIcon
          data-slot="theme-sun"
          icon={Sun03Icon}
          strokeWidth={1.8}
          className="col-start-1 row-start-1"
        />
        <HugeiconsIcon
          data-slot="theme-moon"
          icon={Moon02Icon}
          strokeWidth={1.8}
          className="col-start-1 row-start-1"
        />
      </span>
    </Button>
  )
}

export { ThemeProvider, ThemeSwitcher, useTheme, type Theme }

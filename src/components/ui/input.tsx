import { part } from "@/components/ui/part"

const Input = part(
  "input",
  "input",
  "peer h-8 w-full min-w-0 rounded-sm border border-input bg-background px-2.5 font-sans text-label text-foreground",
  "placeholder:text-muted-foreground",
  "focus-ring outline-transparent focus-visible:outline-ring",
  "transition-[outline-width,outline-offset,var(--theme-color-properties)] duration-base ease-out",
  "aria-invalid:outline-destructive aria-invalid:animate-shake",
  "disabled:cursor-not-allowed disabled:bg-disabled disabled:text-disabled-foreground disabled:placeholder:text-disabled-foreground",
  "file:me-2 file:h-6 file:border-0 file:bg-transparent file:font-sans file:text-label file:font-bold file:text-foreground",
  "[&::-webkit-search-cancel-button]:appearance-none [&::-webkit-search-decoration]:appearance-none"
)

export { Input }

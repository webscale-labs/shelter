import { part } from "@/components/ui/part"

/* `peer-data-disabled` covers Base UI controls, which render a span and mark it `data-disabled`. */
const Label = part(
  "label",
  "label",
  "flex items-center gap-2 font-sans text-label font-bold text-foreground select-none",
  "peer-disabled:cursor-not-allowed peer-disabled:text-disabled-foreground",
  "peer-data-disabled:cursor-not-allowed peer-data-disabled:text-disabled-foreground",
  "group-data-[disabled=true]:pointer-events-none group-data-[disabled=true]:text-disabled-foreground"
)

export { Label }

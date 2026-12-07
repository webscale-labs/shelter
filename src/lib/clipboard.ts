import { toast } from "sonner";

/** Copies `text` to the clipboard and confirms with a `message` toast, or reports the failure. */
export function copyWithToast(text: string, message: string) {
  navigator.clipboard.writeText(text).then(
    () => toast.success(message),
    () => toast.error("Couldn't copy to the clipboard"),
  );
}

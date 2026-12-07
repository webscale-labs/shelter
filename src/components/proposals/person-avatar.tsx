import { Avatar, AvatarFallback, AvatarImage } from "@/components/ui/avatar";

export function PersonAvatar({ name, avatarUrl }: { name: string; avatarUrl?: string | null }) {
  return (
    <Avatar size="sm">
      {avatarUrl && <AvatarImage src={avatarUrl} alt="" />}
      <AvatarFallback aria-hidden>{name.slice(0, 1)}</AvatarFallback>
    </Avatar>
  );
}

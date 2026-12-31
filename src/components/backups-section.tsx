import type { BackupStatus, RestoredBackup } from "$/backup_status";
import { ConfirmKeyCopy } from "@/components/confirm-key-copy";
import { ConfirmRestore } from "@/components/confirm-restore";
import { SettingsError, SettingsSection } from "@/components/settings-nav";
import { siteLinks } from "@/components/shell/links";
import { Time } from "@/components/time";
import { formatSize, plural } from "@/lib/format";

/** The backups of the server's database, and what an admin has to do for them. */
export function BackupsSection({ status }: { readonly status: BackupStatus }) {
  const { problem, failure, restored, keyCopiedAt } = status;
  return (
    <SettingsSection id="backups" title="Backups" description={<>
      Of this server’s database. <code className="font-mono">shelter-server restore</code> gets it back.
    </>}>
      {problem !== null && <SettingsError>{problem}</SettingsError>}
      {failure && <Note><p>Failing since <Time value={failure.since} format="dateTime" />: {failure.why}</p></Note>}
      {restored && <Restored backup={restored} />}
      {status.minutes === 0 && <Note><p>This server makes no backups: it runs with --database-backup-minutes=0.</p></Note>}
      {keyCopiedAt === null && <ConfirmKeyCopy fingerprint={status.key} />}

      <dl className="grid grid-cols-[auto_minmax(0,1fr)] gap-x-4 gap-y-1.5 text-caption">
        <dt className="text-muted-foreground">Last backup</dt>
        <dd>{status.madeAt === null ? "None yet" : <><Time value={status.madeAt} /> · {formatSize(status.newestBytes)}</>}</dd>
        <dt className="text-muted-foreground">Last test</dt>
        <dd>{status.testedAt === null ? "None passed yet" : <Time value={status.testedAt} />}</dd>
        <dt className="text-muted-foreground">Kept</dt>
        <dd>{status.count} {plural(status.count, "backup")} · {formatSize(status.bytes)}</dd>
        <dt className="text-muted-foreground">Stored in</dt>
        <dd className="wrap-anywhere font-mono">{status.store}</dd>
        {keyCopiedAt !== null && <>
          <dt className="text-muted-foreground">Copy of the key</dt>
          <dd>Confirmed <Time value={keyCopiedAt} format="date" /> · <span className="font-mono">{status.key}</span></dd>
        </>}
      </dl>

      {status.isLocal && (
        <p className="text-caption text-muted-foreground">
          All files of this server are on its own disk, also the backups. If that disk dies, everything is lost. Copy
          this folder to another machine every day.
        </p>
      )}
    </SettingsSection>
  );
}

function Restored({ backup }: { readonly backup: RestoredBackup }) {
  return (
    <Note>
      <p className="font-semibold">
        Restored <Time value={backup.restoredAt} format="dateTime" /> from backup {backup.number}
      </p>
      <p>
        What people changed after <Time value={backup.madeAt} format="dateTime" /> is lost. Look at{" "}
        <a href={siteLinks.inviteContributors} className="text-accent link-underline">accounts, roles and invites</a>, at
        who can see which project, at secrets and signing keys, and at what is deployed. Resume the{" "}
        <a href={siteLinks.ciRunners} className="text-accent link-underline">CI runners</a>.
      </p>
      {backup.isReversible && (
        <p>
          For a day after the restore, you can still take another backup, with{" "}
          <code className="font-mono whitespace-nowrap">restore --number</code>.
        </p>
      )}
      {backup.held && <ConfirmRestore held={backup.held} />}
    </Note>
  );
}

function Note({ children }: { readonly children: React.ReactNode }) {
  return (
    <div className="flex flex-col gap-1.5 rounded-md border border-warning/40 bg-warning/10 px-3 py-2 text-caption text-foreground">
      {children}
    </div>
  );
}

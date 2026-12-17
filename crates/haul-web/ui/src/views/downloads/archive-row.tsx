import {
  AlertTriangle,
  Ban,
  ChevronDown,
  ChevronRight,
  CircleHelp,
  FileArchive,
  KeyRound,
  LoaderCircle,
  Lock,
  Pause,
  Play,
  RotateCw,
  Trash2,
  X,
} from 'lucide-react';
import { type FormEvent, type RefObject, memo, useMemo, useRef, useState } from 'react';
import { ConfirmButton } from '@/components/confirm-button';
import { FileName } from '@/components/file-name';
import { HostName, HostNames, HostPicker, hostLabel } from '@/components/host-picker';
import { IconButton } from '@/components/icon-button';
import { Infobar } from '@/components/infobar';
import { SecretInput } from '@/components/secret-input';
import { Button } from '@/components/ui/button';
import { bulk, report } from '@/lib/api';
import type { ArchiveView } from '@/lib/bindings/ArchiveView';
import type { Command } from '@/lib/bindings/Command';
import type { ItemView } from '@/lib/bindings/ItemView';
import type { UnassignedHost } from '@/lib/bindings/UnassignedHost';
import { archiveCaption } from '@/lib/captions';
import { item } from '@/lib/client';
import { bytes, plural } from '@/lib/format';
import { pickMany, picking } from '@/lib/selection';
import { currentState } from '@/lib/store';
import { cn } from '@/lib/utils';
import { toggleArchive } from '@/views/downloads/entries';
import {
  Bar,
  COLUMNS,
  type CommandButton,
  CommandButtons,
  InlineRate,
  Lead,
  ROW,
  Rate,
  type RowContext,
} from '@/views/downloads/row';

// The password of an encrypted archive, typed in: Haul keeps it with the
// archive and extracts with it.
function PasswordBar({ a, input }: { a: ArchiveView; input: React.RefObject<HTMLInputElement | null> }) {
  const [password, setPassword] = useState('');
  const [busy, setBusy] = useState(false);
  const submit = async (e: FormEvent) => {
    e.preventDefault();
    if (busy) return;
    setBusy(true);
    try {
      await item.extract(a.ids[0] ?? '', password);
      setPassword('');
      input.current?.blur();
    } catch (error) {
      report(error);
    } finally {
      setBusy(false);
    }
  };
  const why =
    a.extract_error === 'none of the passwords fits'
      ? 'None of the passwords fits this archive.'
      : 'This archive is encrypted.';
  return (
    <div className="mt-2.5 flex flex-col gap-1.5 pl-[68px]">
      <Infobar
        kind="caution"
        actions={
          <form className="flex items-center gap-2" onSubmit={submit}>
            <SecretInput
              ref={input}
              required
              value={password}
              placeholder="Password"
              aria-label={`Password for ${a.name}`}
              onChange={(e) => setPassword(e.target.value)}
            />
            <Button type="submit" size="sm" disabled={busy}>
              Extract
            </Button>
          </form>
        }
      >
        {why}
      </Infobar>
      <p className="text-xs text-muted-foreground">
        Haul keeps the password with this archive. Passwords that open many archives go under Settings › Archive
        passwords, tried on every one.
      </p>
    </div>
  );
}

// The parts of an archive whose own buttons do one of `commands`, read from
// the live store on click so ArchiveRow does not depend on the whole State.
function partsWith(a: ArchiveView, ...commands: Command[]) {
  const items = currentState()?.items ?? [];
  const ids = new Set(a.ids);
  return items.filter((i) => ids.has(i.id) && i.commands.some((c) => commands.includes(c))).map((i) => i.id);
}

// Pause, resume, retry or remove the parts together, and extract them once
// they are all done. Removing the archive also clears its unassigned copies.
function ArchiveActions({ a, bin, focusPassword }: { a: ArchiveView; bin: string; focusPassword: () => void }) {
  const extract = () => item.extract(a.ids[0] ?? '').catch(report);
  const remove = () => bulk([...a.ids, ...a.unassigned.flatMap((u) => u.ids)], 'remove');
  const resume = () => bulk(partsWith(a, 'start', 'resume'), 'resume');
  const buttons: Partial<Record<Command, CommandButton>> = {
    extract: { label: 'Extract', icon: FileArchive, action: extract },
    extract_again: { label: 'Extract again', icon: FileArchive, action: extract },
    pause: { label: 'Pause the parts', icon: Pause, action: () => bulk(partsWith(a, 'pause'), 'pause') },
    start: { label: 'Start the parts', icon: Play, action: resume },
    resume: { label: 'Resume the parts', icon: Play, action: resume },
    retry: { label: 'Retry the failed parts', icon: RotateCw, action: () => bulk(partsWith(a, 'retry'), 'retry') },
    password: { label: 'Enter the password', icon: KeyRound, action: async () => focusPassword() },
    recycle: { label: `Move the parts to the ${bin}`, icon: Trash2, action: remove },
    // Partial files go with them, so it asks twice, as a part's own Remove does.
    remove_partial: { label: 'Remove the parts', confirm: 'Delete partial files?', icon: X, action: remove },
    clear: { label: 'Clear the parts from the list', icon: X, action: remove },
    remove: { label: 'Remove the parts', icon: X, action: remove },
  };
  return <CommandButtons commands={a.commands} buttons={buttons} />;
}

// Concise summary of unassigned copies attached to the release, kept strictly
// separate from confirmed part counts and mirrors.
function unassignedSummary(unassigned: UnassignedHost[]): string {
  if (!unassigned.length) return '';
  let conflicts = 0;
  let pending = 0;
  let dead = 0;
  for (const u of unassigned) {
    if (u.state === 'conflict') conflicts += u.links;
    else if (u.state === 'dead') dead += 1;
    else pending += u.links;
  }
  const bits: string[] = [];
  if (conflicts) bits.push(plural(conflicts, 'conflict'));
  if (pending) bits.push(plural(pending, 'unidentified link'));
  if (dead) bits.push(plural(dead, 'dead host copy', 'dead host copies'));
  return bits.join(' · ');
}

// One rolled-up host entry of anonymous same-wrapper copies (or quarantined
// conflicts) shown inside an expanded archive, visually distinct from
// confirmed part rows and never counted in progress or bytes.
export const UnassignedRow = memo(function UnassignedRow({ u, off }: { u: UnassignedHost; off: Set<string> }) {
  const meta = {
    checking: {
      icon: LoaderCircle,
      iconClass: 'animate-spin text-muted-foreground',
      badge: 'Unassigned',
      badgeClass: 'border-border text-muted-foreground',
      status: 'Not yet identified · checking…',
      tone: 'text-muted-foreground',
    },
    unidentified: {
      icon: CircleHelp,
      iconClass: 'text-muted-foreground',
      badge: 'Unassigned',
      badgeClass: 'border-border text-muted-foreground',
      status: 'Not yet identified',
      tone: 'text-muted-foreground',
    },
    gated: {
      icon: Lock,
      iconClass: 'text-warn-strong',
      badge: 'Unassigned',
      badgeClass: 'border-warn-line text-warn-strong',
      status: 'Not yet identified · gated',
      tone: 'text-warn-strong',
    },
    dead: {
      icon: Ban,
      iconClass: 'text-muted-foreground',
      badge: 'Copy gone',
      badgeClass: 'border-border text-muted-foreground',
      status: 'Host copy is gone',
      tone: 'text-muted-foreground',
    },
    conflict: {
      icon: AlertTriangle,
      iconClass: 'text-destructive',
      badge: 'Conflict',
      badgeClass: 'border-destructive/40 text-destructive',
      status: 'Mismatched part · not attached',
      tone: 'text-destructive',
    },
  }[u.state];
  const Icon = meta.icon;
  const detail = [meta.status, u.reason].filter(Boolean).join(' · ');
  return (
    <li className="group/row border-t border-dashed bg-muted/20 px-4 py-2 pl-11 transition-colors [contain-intrinsic-size:auto_48px] [content-visibility:auto]">
      <div className={ROW}>
        <span className={COLUMNS.lead}>
          <span className="w-8" />
          <Icon aria-hidden className={cn('size-4', meta.iconClass)} />
        </span>
        <div className={COLUMNS.title}>
          <div className="flex min-w-0 items-center gap-2 text-sm">
            <span className="truncate font-medium text-muted-foreground">
              <HostName host={u.host} off={off.has(u.host)} />
            </span>
            <span className="shrink-0 text-xs text-muted-foreground">{plural(u.links, 'link')}</span>
            <span
              className={cn('shrink-0 rounded-full border px-1.5 py-0.5 text-[11px] leading-none', meta.badgeClass)}
            >
              {meta.badge}
            </span>
          </div>
          <div className={cn('truncate text-xs', meta.tone)} title={detail}>
            {detail}
          </div>
        </div>
        <div className={COLUMNS.progress} />
        <div className={COLUMNS.rate} />
        <div className={COLUMNS.actions}>
          <ConfirmButton
            iconOnly
            icon={<X />}
            label={`Remove ${u.host} unassigned copies`}
            action={() => bulk(u.ids, 'remove')}
          />
        </div>
      </div>
    </li>
  );
});

// An archive in parts as one row, like JDownloader's packages: it sums up
// the whole archive, and opens to show the parts this view has.
export const ArchiveRow = memo(function ArchiveRow({
  a,
  members,
  ctx,
  order,
  checked,
  selecting,
  open,
  searching,
}: {
  a: ArchiveView;
  members: ItemView[];
  ctx: RowContext;
  order: RefObject<string[]>;
  checked: boolean | 'indeterminate';
  selecting: boolean;
  open: boolean;
  searching: boolean;
}) {
  const password = useRef<HTMLInputElement>(null);
  const ids = useMemo(() => members.map((i) => i.id), [members]);
  const lead = [`${a.ids.length} parts`, a.size ? bytes(a.size) : null].filter(Boolean).join(' · ');
  // The host part, which chooses the host for every part when they have
  // several; a host that is off is greyed out.
  const off = ctx.off;
  const others = a.other_hosts ? plural(a.other_hosts, 'other host') : null;
  const host = [a.hosts.join(', '), others].filter(Boolean).join(' · ');
  const rest = [a.package || null, a.source_name && a.source_name !== a.package ? `from ${a.source_name}` : null]
    .filter(Boolean)
    .join(' · ');
  const extra = unassignedSummary(a.unassigned);
  const sub = [lead, host, rest, extra, a.slowed].filter(Boolean).join(' · ');
  // Once every part is done, the bar and its caption are the unpacking's.
  const share = a.extract === 'extracting' ? (a.extract_progress ?? 0) : a.share;
  const label = open ? 'Hide the parts' : 'Show the parts';
  const asking = a.commands.includes('password');
  return (
    // biome-ignore lint/a11y/useKeyWithClickEvents: the row's checkbox is its keyboard way in
    <li
      className={cn(
        'group/row border-t px-4 py-2.5 transition-colors [contain-intrinsic-size:auto_58px] [content-visibility:auto]',
        checked === true && 'bg-accent hover:bg-accent',
      )}
      onMouseDown={(e) => e.shiftKey && e.preventDefault()}
      onClick={(e) => {
        if ((e.target as HTMLElement).closest('button, a, input, form, [role=menu]')) return;
        if (picking(e)) pickMany(ids, order.current, { toggle: true, range: e.shiftKey });
      }}
    >
      <div className={ROW}>
        <Lead
          status={a.status}
          archive
          checked={checked}
          selecting={selecting}
          label={`Select the parts of ${a.name}`}
          onCheck={(e) => pickMany(ids, order.current, { toggle: true, range: e.shiftKey })}
          before={
            // A search opens every archive, so the button has nothing to do;
            // it keeps its place, so the title does not jump while typing.
            <IconButton
              label={label}
              size="icon-sm"
              aria-expanded={open}
              className={cn(searching && 'invisible')}
              onClick={() => toggleArchive(a.key)}
            >
              {open ? <ChevronDown className="size-5" /> : <ChevronRight className="size-5" />}
            </IconButton>
          }
        />
        <div className={COLUMNS.title}>
          <FileName name={a.name} />
          <div className="truncate text-xs text-muted-foreground" title={sub}>
            {lead}
            {host ? ' · ' : null}
            <HostPicker
              ids={ids}
              hosts={a.all_hosts}
              off={off}
              chosen={a.download_from}
              label={hostLabel(
                <>
                  <HostNames hosts={a.hosts} off={off} />
                  {a.hosts.length && others ? ' · ' : null}
                  {others}
                </>,
                { picked: Boolean(a.download_from), preferred: false },
              )}
            />
            {rest ? ` · ${rest}` : null}
            {extra ? (
              <span
                className={
                  a.unassigned.some((u) => u.state === 'conflict') ? 'text-destructive' : 'text-muted-foreground/80'
                }
              >
                {' '}
                · {extra}
              </span>
            ) : null}
          </div>
        </div>
        <div className={COLUMNS.progress}>
          <Bar value={Math.min(100, share * 100)} status={a.extract === 'failed' ? 'error' : a.status} />
          <div
            className={cn(
              'mt-1.5 truncate text-xs tabular-nums',
              a.extract === 'failed' ? 'text-destructive' : 'text-muted-foreground',
            )}
            title={
              a.extract === 'failed'
                ? a.extract_error
                : a.missing.length
                  ? `Missing: ${a.missing.join(', ')}`
                  : a.size
                    ? `${bytes(a.done)} of ${bytes(a.size)}`
                    : undefined
            }
          >
            {archiveCaption(a)}
            <InlineRate speed={a.speed} />
          </div>
        </div>
        <div className={COLUMNS.rate}>
          <Rate speed={a.speed} size={a.size} done={a.done} slowed={Boolean(a.slowed)} />
        </div>
        <ArchiveActions a={a} bin={ctx.bin} focusPassword={() => password.current?.focus()} />
      </div>
      {asking ? <PasswordBar a={a} input={password} /> : null}
    </li>
  );
});

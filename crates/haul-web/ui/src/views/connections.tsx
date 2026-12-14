import { Globe, KeyRound, Monitor, RotateCw, Shield } from 'lucide-react';
import { useEffect, useState } from 'react';
import { Hint } from '@/components/hint';
import { Infobar } from '@/components/infobar';
import { PageHeader, PageScroll } from '@/components/page';
import {
  AccountField,
  LinesField,
  NumberField,
  Section,
  SettingCard,
  SettingRow,
  SettingSwitch,
  SwitchCard,
  TextField,
} from '@/components/setting-card';
import { SettingsTabs } from '@/components/settings-tabs';
import { Button } from '@/components/ui/button';
import { Checkbox } from '@/components/ui/checkbox';
import { Label } from '@/components/ui/label';
import { ToggleGroup, ToggleGroupItem } from '@/components/ui/toggle-group';
import { report, save } from '@/lib/api';
import type { SettingsView } from '@/lib/bindings/SettingsView';
import type { State } from '@/lib/bindings/State';
import { connections } from '@/lib/client';
import { plural } from '@/lib/format';
import { envNote, useSettings } from '@/lib/settings';
import { toast } from '@/lib/toast';

// Asks before the line is cut, in place, with what it does to downloads; no
// timer to race.
function Redial({ s }: { s: State }) {
  const [asking, setAsking] = useState(false);
  const [busy, setBusy] = useState(false);
  const r = s.reconnect;
  if (r.busy || busy) {
    return (
      <Button variant="outline" disabled>
        <RotateCw className="animate-spin" />
        Getting a new IP…
      </Button>
    );
  }
  if (r.blocked) {
    return (
      <Hint text={r.blocked} wrap>
        <Button variant="outline" disabled>
          <RotateCw />
          Get a new IP
        </Button>
      </Hint>
    );
  }
  if (!asking) {
    return (
      <Button variant="outline" onClick={() => setAsking(true)}>
        <RotateCw />
        Get a new IP
      </Button>
    );
  }
  // Only those on your own line: downloads through a proxy go on.
  const onLine = r.on_line;
  const what = onLine
    ? `${plural(onLine, 'download pauses', 'downloads pause')} and then resume.`
    : 'Nothing downloads on your line.';
  return (
    <>
      <span className="text-sm text-muted-foreground">Cuts your line for a few seconds. {what}</span>
      <Button
        onClick={async () => {
          setAsking(false);
          setBusy(true);
          try {
            const out = await connections.reconnect();
            toast(`New IP: ${out.address}`, 'success');
          } catch (error) {
            report(error);
          } finally {
            setBusy(false);
          }
        }}
      >
        <RotateCw />
        Cut the line now
      </Button>
      <Button variant="ghost" onClick={() => setAsking(false)}>
        Cancel
      </Button>
    </>
  );
}

// Getting this line a new public address, in one card: how it is done (the
// router, with its login when it wants one, or a command of the user's own),
// then the button that does it now and the switch that lets Haul do it on
// its own.
function YourLine({ s, d }: { s: State; d: SettingsView }) {
  useEffect(() => {
    connections.findRouter().catch(() => {});
  }, []);
  const [mode, setMode] = useState<'router' | 'command'>(d.reconnect_command ? 'command' : 'router');
  useEffect(() => {
    if (d.reconnect_command) setMode('command');
  }, [d.reconnect_command]);
  const r = s.reconnect;
  const found = r.router
    ? `${r.router} found on your network.`
    : 'No router answered on this network yet; a command of your own works with any.';
  return (
    <SettingCard
      icon={Globe}
      title="Router"
      description={`${found} Hosts limit what one address may fetch; a new IP usually brings a fresh allowance.`}
    >
      {/* How first: nothing below works without the router's login, or a
          command of the user's own. */}
      <SettingRow
        title="How"
        description={
          mode === 'router'
            ? (envNote(d, 'router_user', 'router_password') ??
              'Haul asks the router over UPnP. A router that redials only over TR-064 with a login, such as a FRITZ!Box, needs that login here (its user is under System › FRITZ!Box Users).')
            : "A command run in the system's shell instead: for a router with neither UPnP nor TR-064, or a VPN app's own command. Haul leaves the router alone."
        }
        controls={
          <ToggleGroup
            type="single"
            variant="outline"
            value={mode}
            aria-label="How Haul gets a new IP"
            onValueChange={(value) => {
              if (!value) return;
              const nextMode = value as typeof mode;
              setMode(nextMode);
              // The command, when set, is what Haul runs: the router needs it gone.
              if (nextMode === 'router' && d.reconnect_command) {
                void save({ reconnect_command: '' }).then((ok) => {
                  if (!ok) setMode('command');
                });
              }
            }}
          >
            <ToggleGroupItem value="router" className="px-3">
              Router
            </ToggleGroupItem>
            <ToggleGroupItem value="command" className="px-3">
              My own command
            </ToggleGroupItem>
          </ToggleGroup>
        }
      >
        {mode === 'router' ? (
          <div className="flex flex-wrap items-center gap-2">
            <AccountField d={d} name="router_user" label="User" secret={false} />
            <AccountField d={d} name="router_password" label="Password" />
          </div>
        ) : (
          <TextField
            d={d}
            name="reconnect_command"
            value={d.reconnect_command ?? ''}
            label="Reconnect command"
            placeholder="my-router-cli reconnect"
            wide
          />
        )}
      </SettingRow>
      {/* What stands in the way, or how the last attempt went. */}
      {r.blocked ? (
        <Infobar kind="caution" title="Cannot get a new IP yet.">
          {`${r.blocked.charAt(0).toUpperCase()}${r.blocked.slice(1)}.`}
        </Infobar>
      ) : r.note ? (
        <Infobar kind={r.failed ? 'critical' : 'success'}>
          {r.note_at ? `${r.note} · ${at(r.note_at)}` : r.note}
        </Infobar>
      ) : null}
      <SettingRow
        title="Get a new IP now"
        disabled={Boolean(r.blocked)}
        description="Cuts the line for a few seconds; downloads on it pause and resume."
        controls={<Redial s={s} />}
      />
      <SettingRow
        title="Get a new IP on its own"
        disabled={Boolean(r.blocked) && !d.reconnect}
        description={
          r.blocked
            ? 'Off until Haul can get a new IP: see above.'
            : 'When a host has slowed your address for the day, or asked it to wait a long while, and no proxy can take over. At most every ten minutes.'
        }
        controls={
          <SettingSwitch
            name="reconnect"
            on={r.blocked && !d.reconnect ? false : d.reconnect}
            disabled={Boolean(r.blocked) && !d.reconnect}
            label="Get a new IP on its own"
          />
        }
      />
    </SettingCard>
  );
}

// NordVPN: its SOCKS5 servers, least loaded first, from the countries picked.
function NordVpn({ s, d }: { s: State; d: SettingsView }) {
  const v = s.services;
  const listed = v.nordvpn_countries.length > 0;
  useEffect(() => {
    if (!listed) connections.nordvpnServers().catch(() => {});
  }, [listed]);
  const [chosen, setChosen] = useState(() => new Set(d.nordvpn_countries));
  const countriesKey = d.nordvpn_countries.join('\n');
  useEffect(() => setChosen(new Set(countriesKey ? countriesKey.split('\n') : [])), [countriesKey]);
  const check = async () => {
    try {
      await connections.nordvpnServers();
      toast("Checked NordVPN's servers", 'success');
    } catch (error) {
      report(error);
    }
  };
  const fixed = envNote(d, 'nordvpn_user', 'nordvpn_password');
  // One card, as the line's: the account, then its servers and countries.
  return (
    <SettingCard
      icon={KeyRound}
      title="NordVPN"
      description={
        fixed ??
        "Its SOCKS5 servers join the proxies, each its own address. Use the service credentials (Nord Account › NordVPN › manual setup), not the account's login."
      }
      controls={
        <>
          <AccountField d={d} name="nordvpn_user" label="Service user" secret={false} />
          <AccountField d={d} name="nordvpn_password" label="Service password" />
          {d.accounts.nordvpn_password || fixed ? (
            <SettingSwitch name="nordvpn_on" on={d.nordvpn_on} label="Use NordVPN" />
          ) : null}
        </>
      }
    >
      <SettingRow
        title="Servers"
        description={
          <>
            {v.error ? <span className="block text-destructive">{v.error}</span> : null}
            {v.nordvpn.length
              ? 'Each is checked through itself before use, and again every hour; one that does not answer gives way to the next least busy.'
              : 'Set the service credentials and a number of servers to use them.'}
          </>
        }
        controls={
          <>
            {v.nordvpn.length || v.error ? (
              <Button variant="outline" onClick={check}>
                <RotateCw />
                Check again
              </Button>
            ) : null}
            <NumberField
              name="nordvpn_servers"
              value={d.nordvpn_servers}
              min={0}
              max={100}
              label="Servers"
              unit="servers"
            />
          </>
        }
      >
        {/* Each server in use: where it is, its name, the address downloads
            through it come from (once checked) and how busy it is. */}
        {v.nordvpn.length ? (
          <ul className="divide-y rounded-lg border text-sm">
            {v.nordvpn.map((x) => (
              <li key={x.host} className="flex flex-wrap items-center gap-x-4 px-3 py-1.5">
                <span className="min-w-40 flex-1">
                  {x.city || x.country} {x.host.split('.')[0]?.replace('socks-', '')}
                </span>
                <span className="font-mono text-xs">{x.address ?? 'not checked yet'}</span>
                <span className="w-20 text-right text-muted-foreground">{x.load}% busy</span>
              </li>
            ))}
          </ul>
        ) : null}
      </SettingRow>
      {listed ? (
        <SettingRow
          title="Countries"
          description="None ticked means every country; the least loaded servers come first."
        >
          <div className="flex flex-wrap gap-2">
            {v.nordvpn_countries.map(([name, n]) => (
              <Label
                key={name}
                className="flex items-center gap-2 rounded-full border px-3 py-1 font-normal has-data-[state=checked]:bg-accent"
              >
                <Checkbox
                  checked={chosen.has(name)}
                  onCheckedChange={(on) => {
                    const prev = chosen;
                    const next = new Set(prev);
                    if (on) next.add(name);
                    else next.delete(name);
                    setChosen(next);
                    void save({ nordvpn_countries: [...next] }, null).then((ok) => {
                      if (!ok) setChosen(prev);
                    });
                  }}
                />
                {name} ({n})
              </Label>
            ))}
          </div>
        </SettingRow>
      ) : null}
    </SettingCard>
  );
}

// The integrations, grouped by what the user already has: the line's
// router, proxies of any kind, and VPN services whose servers become
// proxies.
function Page({ s, d }: { s: State; d: SettingsView }) {
  const pool = s.pool_summary;
  const proxies = Boolean(d.proxy || d.proxies.length);
  return (
    <>
      {/* Only once there is a choice to report: with nothing set up, every
          download simply uses the line. */}
      {pool.why || pool.configured ? (
        <SettingCard
          icon={Shield}
          title={`In use: ${pool.label}`}
          description={
            pool.why ? (
              <span className="text-warn-strong">{pool.why}</span>
            ) : (
              pool.sources.map((x) => `${x.name}: ${x.status}`).join(' · ')
            )
          }
        >
          {pool.pages_note ? <p className="text-sm text-warn-strong">{pool.pages_note}</p> : null}
        </SettingCard>
      ) : null}
      <Section>Your line</Section>
      <YourLine s={s} d={d} />
      {proxies || s.services.nordvpn.length ? (
        <SwitchCard
          icon={Monitor}
          title="Also download without a proxy"
          description="Your own connection as one more address beside the proxies and VPN servers. Hosts then see your real IP address for the downloads it takes."
          name="proxy_with_direct"
          on={d.proxy_with_direct}
        />
      ) : null}
      <Section>Proxies</Section>
      {proxies ? (
        <SwitchCard
          icon={Shield}
          title="Use the proxies"
          description="Off keeps them listed but leaves them out; VPN servers go on."
          name="proxies_on"
          on={d.proxies_on}
        />
      ) : null}
      <SettingCard
        icon={Shield}
        title="Proxy"
        description={
          envNote(d, 'proxy') ??
          'Every host goes through the proxies unless you allow it direct under Hosts. Leave empty to connect directly.'
        }
      >
        <TextField
          d={d}
          name="proxy"
          value={d.proxy ?? ''}
          label="Proxy"
          placeholder="socks5://user:pass@host:1080"
          secret
          wide
        />
      </SettingCard>
      <SettingCard
        icon={Shield}
        title="More proxies"
        description="One per line. Each download takes the proxy with the fewest downloads from its host, so a host's limits per address (downloads at once, daily quotas, waits) apply to each one. A VPN's SOCKS5 servers, local WireGuard-to-SOCKS5 ports or a bought list all fit."
      >
        <LinesField
          name="proxies"
          lines={d.proxies}
          label="More proxies, one per line"
          placeholder={'socks5://user:pass@amsterdam.example:1080\nsocks5://127.0.0.1:1081'}
        />
      </SettingCard>
      {proxies ? (
        <SwitchCard
          icon={RotateCw}
          title="New connection for every download"
          description="For a proxy that gives each connection another address (a rotating endpoint), so each download gets its own."
          name="proxy_fresh_connections"
          on={d.proxy_fresh_connections}
        />
      ) : null}
      <Section>VPN services</Section>
      <NordVpn s={s} d={d} />
    </>
  );
}

// When a note from earlier was written: a clock time today, with the date
// before that, since the note stays until the next attempt.
function at(secs: number) {
  const when = new Date(secs * 1000);
  const today = when.toDateString() === new Date().toDateString();
  const time = when.toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' });
  return today ? `at ${time}` : `${when.toLocaleDateString([], { month: 'short', day: 'numeric' })}, ${time}`;
}

export function Connections({ s }: { s: State }) {
  const d = useSettings(s.config_version);
  return (
    <>
      <PageHeader title="Settings" tabs={<SettingsTabs current="connections" />} />
      <PageScroll>{d ? <Page s={s} d={d} /> : null}</PageScroll>
    </>
  );
}

import { useQuery } from '@tanstack/react-query';
import { Check, Copy, Download, Loader2, ShieldAlert, ShieldCheck } from 'lucide-react';
import { useId, useRef, useState, type KeyboardEvent } from 'react';
import { Trans, useTranslation } from 'react-i18next';

import { InstallHistory } from '@/components/InstallHistory';
import { ErrorCard } from '@/components/ErrorCard';
import { Button } from '@/components/ui/button';
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from '@/components/ui/card';
import { Label } from '@/components/ui/label';
import { Select } from '@/components/ui/select';
import { useAuth } from '@/lib/auth';
import { apiFetch, apiFetchBlob, formatError } from '@/lib/api';
import type { BackendSigningKey } from '@/lib/signing';
import { toast } from 'sonner';

const FALLBACK_FILENAME = 'kanade-agent-installer.zip';

const TABS = ['install', 'history'] as const;
type Tab = (typeof TABS)[number];

// Pull the download filename out of the installer's Content-Disposition
// header (`attachment; filename="kanade-agent-installer-<version>.zip"` /
// `…-<version>-linux-<arch>.tar.gz` / `…-<version>-macos-aarch64.tar.gz`).
// Kept pure and exported so the parsing
// is testable without a DOM — the same reason lib/signing.ts stays out of
// its badge component.
export function installerFilename(contentDisposition: string | null): string {
  const m = /filename="?([^";]+)"?/i.exec(contentDisposition ?? '');
  return m?.[1]?.trim() || FALLBACK_FILENAME;
}

export type InstallerOs = 'windows' | 'linux' | 'macos';
export type InstallerArch = 'x86_64' | 'aarch64';

// Initial OS for the toggle, guessed from the browser. `platform` is
// `navigator.userAgentData.platform` (Chromium) — more reliable than the UA
// string, which is frozen/reduced there — with the plain UA as fallback.
// 'Win' → windows, 'Mac'/'macOS' (`Macintosh; Intel Mac OS X`, client hint
// `macOS`) → macos, 'Linux'/'X11' → linux; anything else defaults to
// 'windows', the dominant endpoint OS. iPadOS/iOS UAs also say "Mac OS X"
// and land on macos — harmless, neither can run the agent anyway.
// Pure + exported so the mapping is unit-testable without a DOM.
export function detectOs(ua: string, platform?: string): InstallerOs {
  const probe = platform || ua;
  if (probe.includes('Win')) return 'windows';
  if (probe.includes('Mac') || probe.includes('macOS')) return 'macos';
  if (probe.includes('Linux') || probe.includes('X11')) return 'linux';
  return 'windows';
}

// The installer download URL. Bare = Windows ZIP; Linux takes the chosen
// arch; macOS is Apple Silicon only (Intel Macs are unsupported — the
// backend 400s `arch=x86_64` there), so it always asks for aarch64 and
// there is no arch choice. Pure + exported so it's unit-testable.
export function installerUrl(os: InstallerOs, arch: InstallerArch): string {
  if (os === 'windows') return '/api/agents/installer';
  return `/api/agents/installer?os=${os}&arch=${os === 'macos' ? 'aarch64' : arch}`;
}

// The copyable one-liner install command for each OS. The script endpoints
// (`installer.ps1` / `installer.sh`) are auth-gated like every other API
// route, so the command embeds the caller's session token as a Bearer
// header and points at the backend that served this SPA (`origin`) —
// correct even when the operator browses through a reverse proxy. Linux
// and macOS share `installer.sh`: the served script branches on
// `uname -s` to fetch the matching tarball (arch from `uname -m` on Linux;
// macOS is Apple Silicon only). Pure + exported
// so the shape is unit-testable.
export function oneLiner(os: InstallerOs, origin: string, token: string): string {
  if (os !== 'windows') {
    // Encode the characters that could leave or expand the quoted argument
    // when the shell evaluates the two-command pipeline writer. Curl also
    // needs escaped literal quotes and backslashes in the config value.
    const quoted = token.replace(/[\\'"$`!]/g, c =>
      `${c === '\\' || c === '"' ? '\\0134' : ''}\\0${c.charCodeAt(0).toString(8)}`,
    );
    // A close-delimited HTTP response can end early without curl failing.
    // Require the final line added by the installer endpoint before invoking sudo.
    const install = [
      'set +x +a; unset script; IFS= read -r input_tty;',
      'if script=$(curl -fsSL -K - "$1") && [[ "$script" == *"$(printf "\\n# kanade-installer-complete")" ]]; then',
      'code=0; printf "%s\\n" "$script" | sudo bash || code=$?;',
      'if [ "$code" -ne 0 ]; then printf "FAILED: Kanade agent installer exited with code %s.\\n" "$code" >&2 || :; fi;',
      'else code=$?; printf "FAILED: Could not download the Kanade agent installer. Check the backend connection and sign-in, then copy a fresh command (exit code %s).\\n" "$code" >&2 || :; fi;',
      'if [[ "$input_tty" == /dev/* ]] && read -r terminal state < <(ps -o tty= -o stat= -p "$$") && [[ "$state" == *+* && "$input_tty" == "/dev/$terminal" ]] && { printf "Press Enter to finish: " >/dev/tty; } 2>/dev/null; then { IFS= read -r _ </dev/tty; } 2>/dev/null || :; fi;',
      'exit "$code"',
    ].join(' ');
    // The eval builtin groups the writer in all three shells. Supply the
    // delimiting newline explicitly: some tty implementations omit it.
    return `eval 'tty || true; printf "\\nheader = \\"Authorization: Bearer %b\\"\\n" "${quoted}"' | bash -c '${install}' kanade-install '${origin}/api/agents/installer.sh'`;
  }
  const quoted = token.replace(/'/g, "''");
  const errorAction = '-ErrorAction Ignore';
  return [
    `& { [CmdletBinding()] param(); $result = @{ExitCode = 1}; $unattended = [Environment]::GetCommandLineArgs() -match '^[-/]noni'; try { $script = [string](irm -UseBasicParsing -ErrorAction Stop -Headers @{Authorization='Bearer ${quoted}'} '${origin}/api/agents/installer.ps1');`,
    // The final marker confirms the download supports reporting status without exiting
    // this session. A child scope still inherits the caller's web cmdlet defaults.
    "if (-not $script.TrimEnd().EndsWith(\"`n# kanade-installer-result-v1\", [StringComparison]::Ordinal)) { throw 'Incomplete or incompatible installer script' }; & ([ScriptBlock]::Create($script)) -KanadeResult $result }",
    "catch { Write-Host 'FAILED: Could not download or run the Kanade agent installer. Check the backend connection and sign-in, then copy a fresh command (exit code 1).' -ForegroundColor Red }",
    // Console input can be attached even in -NonInteractive mode. Other hosts
    // can also reject Read-Host, so a refused pause must not mask the result.
    "finally { $global:LASTEXITCODE = $result.ExitCode; Set-Variable -Scope 1 -Name LASTEXITCODE -Value $result.ExitCode; if (-not $unattended -and -not [Console]::IsInputRedirected) { try { $null = Read-Host 'Press Enter to finish' -ErrorAction Stop } catch {} } };",
    // Mark $? false without raising a terminating native error in the caller.
    `if ($result.ExitCode -ne 0) { $PSCmdlet.WriteError([System.Management.Automation.ErrorRecord]::new([Exception]::new('Kanade agent installer failed.'), 'KanadeInstallerFailed', [System.Management.Automation.ErrorCategory]::NotSpecified, $null)) } } ${errorAction}`,
  ].join(' ');
}

// First-time agent install for END USERS (the download-only account): no
// options beyond the OS/arch — `GET /api/agents/installer` always builds
// the package from the latest release with the NATS settings and (on
// Windows, when the backend signs commands) the signing public key baked in
// server-side. The page is the only one a restricted installer account can
// reach; the endpoint is gated by the `agent-install` feature, not by role.
export function AgentInstall() {
  const { t } = useTranslation('agent-install');
  const { hasRole, canSee } = useAuth();
  const canViewHistory = hasRole('operator') && canSee('agent-install');
  const [tab, setTab] = useState<Tab>('install');
  const tabsId = useId();
  const tabRefs = useRef<Record<Tab, HTMLButtonElement | null>>({ install: null, history: null });

  // Reset the selection before rendering if permissions change.
  if (!canViewHistory && tab === 'history') setTab('install');
  const showHistory = canViewHistory && tab === 'history';

  function onTabKeyDown(e: KeyboardEvent) {
    const i = TABS.indexOf(tab);
    let next: Tab | undefined;
    if (e.key === 'ArrowRight') next = TABS[(i + 1) % TABS.length];
    else if (e.key === 'ArrowLeft') next = TABS[(i - 1 + TABS.length) % TABS.length];
    else if (e.key === 'Home') next = TABS[0];
    else if (e.key === 'End') next = TABS[TABS.length - 1];
    if (next) {
      e.preventDefault();
      setTab(next);
      tabRefs.current[next]?.focus();
    }
  }

  // Preselect the visitor's own OS — the common case is downloading the
  // installer on (or for) a machine of the same platform. userAgentData is
  // Chromium-only; absent elsewhere, the UA string carries the same hint.
  const [os, setOs] = useState<InstallerOs>(() =>
    detectOs(
      navigator.userAgent,
      (navigator as { userAgentData?: { platform?: string } }).userAgentData?.platform,
    ),
  );
  // Linux architecture: the browser can't reliably tell the host CPU, so
  // guess the common case (x86_64); selectOs re-seeds it on every OS
  // switch. macOS has no choice — Apple Silicon only (installerUrl).
  const [arch, setArch] = useState<InstallerArch>('x86_64');
  const [downloading, setDownloading] = useState(false);
  // Session token embedded into the one-liner — same accessor as
  // lib/api.ts / lib/auth.tsx (`localStorage.kanade_token`). Read once:
  // the embedded token expires with the session anyway, so live-tracking
  // changes buys nothing. Absent token (shouldn't happen behind the auth
  // gate) → the one-liner block is hidden.
  const [token] = useState(() => localStorage.getItem('kanade_token') ?? '');
  const [copied, setCopied] = useState(false);

  const command = token ? oneLiner(os, window.location.origin, token) : '';

  async function copyOneLiner() {
    // Same rule as MfaCard's copySecret: only claim success once the write
    // actually resolves — a false "copied" (insecure origin, denied
    // permission) would strand the operator.
    try {
      await navigator.clipboard.writeText(command);
      setCopied(true);
      setTimeout(() => setCopied(false), 1500);
      toast.success(t('oneLiner.copied'));
    } catch {
      toast.error(t('oneLiner.copyFailed'));
    }
  }

  // Switching OS re-seeds the (Linux-only) arch with its default, so an
  // earlier pick never silently carries over.
  function selectOs(next: InstallerOs) {
    if (next === os) return;
    setOs(next);
    setArch('x86_64');
  }

  // Same query key + staleTime as the Agents page: this backend's signing
  // key only changes on an operator rotation, which restarts the backend.
  // `/api/command-signing` is one of the few routes a restricted account may
  // still call, so this works for the download-only user too.
  const signingQ = useQuery({
    queryKey: ['command-signing'],
    queryFn: () => apiFetch<BackendSigningKey>('/api/command-signing'),
    staleTime: Infinity,
  });

  const signing = signingQ.data;
  const isSigning = !!signing?.kid && !!signing?.fingerprint;

  async function download() {
    setDownloading(true);
    try {
      let filename = FALLBACK_FILENAME;
      const apiUrl = installerUrl(os, arch);
      const blob = await apiFetchBlob(apiUrl, {}, (res) => {
        filename = installerFilename(res.headers.get('Content-Disposition'));
      });
      const url = URL.createObjectURL(blob);
      const a = document.createElement('a');
      a.href = url;
      a.download = filename;
      document.body.appendChild(a);
      a.click();
      a.remove();
      // Same deferred revoke as the Collect page — revoking immediately
      // after click() can abort the download in Safari before it starts.
      setTimeout(() => URL.revokeObjectURL(url), 1000);
    } catch (e) {
      toast.error(formatError(e));
    } finally {
      setDownloading(false);
    }
  }

  const installPanel = (
    <div
      id={`${tabsId}-install-panel`}
      role={canViewHistory ? 'tabpanel' : undefined}
      aria-labelledby={canViewHistory ? `${tabsId}-install-tab` : undefined}
      tabIndex={canViewHistory ? 0 : undefined}
      hidden={showHistory}
      className="space-y-6"
    >
      {/* OS toggle — switches both the instructions and the download
          target. aria-pressed toggle buttons, not the WAI-ARIA tabs
          pattern: three options don't justify the roving-tabindex +
          arrow-key machinery the Settings tabs carry. */}
      <div className="inline-flex rounded-md border border-border bg-card text-sm overflow-hidden">
        {(['windows', 'linux', 'macos'] as const).map((k) => (
          <button
            key={k}
            type="button"
            aria-pressed={os === k}
            onClick={() => selectOs(k)}
            className={os === k ? 'px-4 h-9 bg-accent/15 text-accent' : 'px-4 h-9 hover:bg-accent/5'}
          >
            {t(`os.${k}`)}
          </button>
        ))}
      </div>

      <Card>
        <CardHeader>
          <CardTitle>{t('instructions.title')}</CardTitle>
          <CardDescription>{t('instructions.description')}</CardDescription>
        </CardHeader>
        <CardContent className="space-y-3 text-sm">
          {os === 'windows' && (
            <>
              <ol className="list-decimal space-y-1.5 pl-5">
                <li>{t('instructions.steps.one')}</li>
                <li>{t('instructions.steps.two')}</li>
                <li>
                  <Trans
                    ns="agent-install"
                    i18nKey="instructions.steps.three"
                    components={{ code: <code />, strong: <strong /> }}
                  />
                </li>
              </ol>
              <ul className="list-disc space-y-1 pl-5 text-muted">
                <li>{t('instructions.autoNote')}</li>
                <li>{t('instructions.windowsNote')}</li>
              </ul>
            </>
          )}
          {os === 'linux' && (
            <>
              <ol className="list-decimal space-y-1.5 pl-5">
                <li>{t('instructions.linux.steps.one')}</li>
                <li>
                  <Trans
                    ns="agent-install"
                    i18nKey="instructions.linux.steps.two"
                    components={{ code: <code /> }}
                  />
                </li>
                <li>
                  <Trans
                    ns="agent-install"
                    i18nKey="instructions.linux.steps.three"
                    components={{ code: <code /> }}
                  />
                </li>
              </ol>
              <ul className="list-disc space-y-1 pl-5 text-muted">
                <li>{t('instructions.linux.systemdNote')}</li>
                <li>{t('instructions.linux.signingNote')}</li>
              </ul>
            </>
          )}
          {os === 'macos' && (
            <>
              <ol className="list-decimal space-y-1.5 pl-5">
                <li>{t('instructions.macos.steps.one')}</li>
                <li>
                  <Trans
                    ns="agent-install"
                    i18nKey="instructions.macos.steps.two"
                    components={{ code: <code /> }}
                  />
                </li>
                <li>
                  <Trans
                    ns="agent-install"
                    i18nKey="instructions.macos.steps.three"
                    components={{ code: <code /> }}
                  />
                </li>
              </ol>
              <ul className="list-disc space-y-1 pl-5 text-muted">
                <li>
                  <Trans
                    ns="agent-install"
                    i18nKey="instructions.macos.launchdNote"
                    components={{ code: <code /> }}
                  />
                </li>
                <li>{t('instructions.macos.gatekeeperNote')}</li>
                <li>{t('instructions.macos.signingNote')}</li>
              </ul>
            </>
          )}
        </CardContent>
      </Card>

      <Card>
        <CardHeader>
          <CardTitle>{t('download.title')}</CardTitle>
          <CardDescription>
            <Trans
              ns="agent-install"
              i18nKey={
                os === 'linux'
                  ? 'download.descriptionLinux'
                  : os === 'macos'
                    ? 'download.descriptionMacos'
                    : 'download.description'
              }
              components={{ code: <code /> }}
            />
          </CardDescription>
        </CardHeader>
        <CardContent className="flex flex-col gap-3">
          <div className="flex items-end gap-3">
            {os === 'linux' && (
              <div className="space-y-1">
                <Label htmlFor="ai-arch">{t('download.archLabel')}</Label>
                <Select
                  id="ai-arch"
                  value={arch}
                  onChange={(e) => setArch(e.target.value as InstallerArch)}
                  className="w-56"
                >
                  <option value="x86_64">{t('download.archOptions.x86_64')}</option>
                  <option value="aarch64">{t('download.archOptions.aarch64')}</option>
                </Select>
              </div>
            )}
            <Button onClick={download} disabled={downloading}>
              {downloading ? (
                <Loader2 className="size-4 mr-2 animate-spin" />
              ) : (
                <Download className="size-4 mr-2" />
              )}
              {t('download.downloadButton')}
            </Button>
          </div>
          {/* One-liner install — the same installer, fetched and run by a
              single pasted command on the target machine. The command
              embeds the session token, so it's hidden when there is none
              (shouldn't happen behind the auth gate). */}
          {token && (
            <div className="space-y-1.5">
              <p className="text-sm font-medium">{t(`oneLiner.label.${os}`)}</p>
              <p className="text-xs text-amber">{t('oneLiner.tokenWarning')}</p>
              <div className="flex items-center gap-2">
                <code className="flex-1 overflow-x-auto whitespace-nowrap rounded-md border border-border bg-bg px-3 py-2 text-xs">
                  {command}
                </code>
                <Button
                  size="sm"
                  variant="secondary"
                  onClick={copyOneLiner}
                  title={t('oneLiner.copyTitle')}
                >
                  {copied ? <Check className="size-3.5" /> : <Copy className="size-3.5" />}
                </Button>
              </div>
              <p className="text-xs text-muted">{t(`oneLiner.hint.${os}`)}</p>
            </div>
          )}
          {/* #1260 status: whether this backend signs commands decides
              whether the package embeds a command-signing public key
              (Windows — Linux/macOS provisioning doesn't exist yet), regardless
              of the OS selected here. */}
          {signingQ.error ? (
            <ErrorCard title={t('signing.errorTitle')} error={signingQ.error} />
          ) : signing && (
            <div className="flex items-start gap-2 text-sm">
              {isSigning ? (
                <>
                  <ShieldCheck className="size-4 mt-0.5 shrink-0 text-success" />
                  <span className="text-muted">
                    <Trans
                      ns="agent-install"
                      i18nKey="signing.enabled"
                      values={{ kid: signing.kid, fingerprint: signing.fingerprint }}
                      components={{ code: <code /> }}
                    />
                  </span>
                </>
              ) : (
                <>
                  <ShieldAlert className="size-4 mt-0.5 shrink-0 text-amber" />
                  <span className="text-muted">{t('signing.disabled')}</span>
                </>
              )}
            </div>
          )}
        </CardContent>
      </Card>
    </div>
  );

  return (
    <div className="space-y-6">
      <div className="flex items-baseline justify-between">
        <h2 className="text-xl">{t('title')}</h2>
        <span className="text-xs text-muted">{t('intro')}</span>
      </div>

      {canViewHistory && (
        <div
          role="tablist"
          aria-label={t('tabs.label')}
          className="inline-flex rounded-md border border-border bg-card text-sm overflow-hidden"
        >
          {TABS.map((k) => (
            <button
              key={k}
              id={`${tabsId}-${k}-tab`}
              ref={(el) => {
                tabRefs.current[k] = el;
              }}
              type="button"
              role="tab"
              aria-controls={`${tabsId}-${k}-panel`}
              aria-selected={tab === k}
              tabIndex={tab === k ? 0 : -1}
              onClick={() => setTab(k)}
              onKeyDown={onTabKeyDown}
              className={tab === k ? 'px-4 h-9 bg-accent/15 text-accent' : 'px-4 h-9 hover:bg-accent/5'}
            >
              {t(`tabs.${k}`)}
            </button>
          ))}
        </div>
      )}

      {installPanel}
      {canViewHistory && (
        <div
          id={`${tabsId}-history-panel`}
          role="tabpanel"
          aria-labelledby={`${tabsId}-history-tab`}
          tabIndex={0}
          hidden={!showHistory}
        >
          {showHistory && <InstallHistory />}
        </div>
      )}
    </div>
  );
}

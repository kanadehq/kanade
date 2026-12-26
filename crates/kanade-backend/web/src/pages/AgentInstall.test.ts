import { describe, expect, test } from 'bun:test';
import { once } from 'node:events';
import { createServer } from 'node:net';

import { detectOs, installerFilename, installerUrl, oneLiner } from './AgentInstall';

// The installer endpoint names its ZIP in Content-Disposition
// (`attachment; filename="kanade-agent-installer-<version>.zip"`). The
// parse must honour that name — it carries the version — and fall back
// to a sane default when the header is missing or malformed.

describe('installerFilename', () => {
  test('parses the quoted filename the backend sends', () => {
    expect(
      installerFilename('attachment; filename="kanade-agent-installer-0.43.99.zip"'),
    ).toBe('kanade-agent-installer-0.43.99.zip');
  });

  test('parses an unquoted filename', () => {
    expect(installerFilename('attachment; filename=kanade-agent-installer.zip')).toBe(
      'kanade-agent-installer.zip',
    );
  });

  test('missing or malformed headers fall back to the default name', () => {
    expect(installerFilename(null)).toBe('kanade-agent-installer.zip');
    expect(installerFilename('attachment')).toBe('kanade-agent-installer.zip');
    expect(installerFilename('attachment; filename=""')).toBe('kanade-agent-installer.zip');
  });
});

// The OS toggle preselects the visitor's own platform. userAgentData.platform
// (Chromium) wins over the UA string when both are present; unrecognized
// platforms fall back to 'windows', the dominant endpoint OS.

describe('detectOs', () => {
  test('Windows UA → windows', () => {
    expect(
      detectOs('Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 Chrome/131.0.0.0'),
    ).toBe('windows');
  });

  test('Linux UA (with and without X11) → linux', () => {
    expect(detectOs('Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 Chrome/131.0.0.0')).toBe(
      'linux',
    );
    expect(detectOs('Mozilla/5.0 (Linux aarch64; rv:133.0) Gecko/20100101 Firefox/133.0')).toBe(
      'linux',
    );
  });

  test('userAgentData.platform takes precedence over the UA string', () => {
    // UA claims Linux, but the (more reliable) client hint says Windows.
    expect(detectOs('Mozilla/5.0 (X11; Linux x86_64)', 'Windows')).toBe('windows');
    expect(detectOs('Mozilla/5.0 (Windows NT 10.0; Win64; x64)', 'Linux')).toBe('linux');
  });

  test('macOS UA and client hint → macos', () => {
    expect(
      detectOs('Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15'),
    ).toBe('macos');
    expect(detectOs('', 'macOS')).toBe('macos');
  });

  test('unrecognized platforms fall back to windows', () => {
    expect(detectOs('')).toBe('windows');
    expect(detectOs('Mozilla/5.0 (compatible; UnknownBot/1.0)', 'Fuchsia')).toBe('windows');
  });
});

describe('oneLiner', () => {
  test('windows: remains pasteable as one line with a quoted Bearer header', () => {
    const cmd = oneLiner('windows', 'https://kanade.example', "it's");
    expect(cmd).not.toMatch(/[\r\n]/);
    expect(cmd).toContain("Authorization='Bearer it''s'");
  });

  test('linux: remains pasteable as a single command with the installer URL', () => {
    const cmd = oneLiner('linux', 'https://kanade.example', 'tok123');
    expect(cmd).not.toMatch(/[\r\n]/);
    expect(cmd).toContain("'https://kanade.example/api/agents/installer.sh'");
  });

  test('macos and linux share the installer command', () => {
    expect(oneLiner('macos', 'https://kanade.example', 'tok123')).toBe(
      oneLiner('linux', 'https://kanade.example', 'tok123'),
    );
  });

  for (const shell of ['bash', 'zsh', 'fish']) {
    test.skipIf(process.platform === 'win32' || !Bun.which(shell))(`${shell}: reject truncation and preserve installer results`, async () => {
      const token = "we'ird\"\\$HOME`!kanade-auth-fixture";
      let script = '#!/bin/sh\n';
      let request = '';
      const server = createServer(socket => {
        socket.once('data', data => {
          request = data.toString();
          socket.end(`HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n${script}`);
        });
      });
      server.listen(0, '127.0.0.1');
      await once(server, 'listening');
      try {
        const address = server.address();
        if (!address || typeof address === 'string') throw new Error('Expected a TCP listener');
        const command = oneLiner(shell === 'zsh' ? 'macos' : 'linux', `http://127.0.0.1:${address.port}`, token);
        // Enable xtrace in the launcher, not in the shell pasting the command.
        const caller = shell === 'bash'
          ? `bash() { ! env | grep -v '^BASH_FUNC_' | grep -Fq 'kanade-auth-fixture' || return 93; env SHELLOPTS="$SHELLOPTS:xtrace" bash "$@"; }; export -nf bash; ${command}`
          : command;
        const run = async (suffix = '') => {
          const child = Bun.spawn(
            [
              'bash', '-c',
              'clean_env() { ! env | grep -E "^[^=]+=.*kanade-auth-fixture|^script=" | grep -qv "^BASH_FUNC_"; }; curl() { clean_env || return 91; command curl "$@"; }; sudo() { clean_env || return 92; echo invoked-sudo; "$@"; }; export -f clean_env curl sudo; export script=unrelated; set -a; export SHELLOPTS; exec "$@"',
              'test', shell, '-c', caller + suffix,
            ],
            { stdin: 'ignore', stdout: 'pipe', stderr: 'pipe' },
          );
          return Promise.all([
            child.exited,
            new Response(child.stdout).text(),
            new Response(child.stderr).text(),
          ]);
        };

        const [truncatedCode, truncatedOut, truncatedErr] = await run();
        expect(truncatedCode).toBe(1);
        expect(truncatedOut).not.toContain('invoked-sudo');
        expect(truncatedErr).toContain('Could not download');
        expect(request).toContain(`Authorization: Bearer ${token}\r\n`);

        script += 'echo installed\n# private-reporting-key\n# kanade-installer-complete\n';
        const [completeCode, completeOut, completeErr] = await run();
        expect(completeCode).toBe(0);
        expect(completeOut).toContain('installed');
        const completeOutput = completeOut + completeErr;
        expect(completeOutput).not.toContain('Press Enter');
        expect(completeOutput).not.toContain('private-reporting-key');
        expect(completeOutput).not.toContain('Authorization: Bearer');

        script = '#!/bin/sh\nexit 37\n# kanade-installer-complete\n';
        const [installCode, , installErr] = await run();
        expect(installCode).toBe(37);
        expect(installErr).toContain('exited with code 37');
        if (process.platform === 'linux' && shell === 'bash') {
          const [closedOutputCode] = await run(' 2>/dev/full');
          expect(closedOutputCode).toBe(37);
        }
      } finally {
        server.close();
      }
    });
  }

  for (const [label, input] of [['Enter', '\n'], ['EOF', '\x04']] as const) {
    test.skipIf(process.platform === 'win32')(`unix: show the result and retain status after ${label}`, async () => {
      const server = Bun.serve({
        hostname: '127.0.0.1',
        port: 0,
        fetch: request => request.headers.get('authorization') === 'Bearer test'
          ? new Response("echo 'connection check failed' >&2\nexit 37\n# kanade-installer-complete\n")
          : new Response('', { status: 401 }),
      });
      const command = oneLiner('linux', server.url.origin, 'test');
      const prompt = Promise.withResolvers<void>();
      const decoder = new TextDecoder();
      let output = '';
      const tty = label === 'EOF'
        ? 'tty() { local name; name=$(command tty) || return; printf "%s" "$name"; }; export -f tty; '
        : '';
      const child = Bun.spawn(
        [
          'bash', '--noprofile', '--norc', '-ic',
          `set -e; export SHELLOPTS; sudo() { "$@"; }; export -f sudo; ${tty}${command}`,
        ],
        {
          terminal: {
            data(_terminal, chunk) {
              output += decoder.decode(chunk, { stream: true });
              if (output.includes('Press Enter to finish:')) prompt.resolve();
            },
          },
        },
      );
      try {
        await Promise.race([
          prompt.promise,
          child.exited.then(code => { throw new Error(`Installer exited before the prompt (${code}):\n${output}`); }),
        ]);
        expect(output).toMatch(/connection check failed[\s\S]*exited with code 37[\s\S]*Press Enter to finish:/);
        expect(child.exitCode).toBeNull();
        child.terminal!.write(input);
        expect(await child.exited).toBe(37);
      } finally {
        if (child.exitCode === null) child.kill();
        child.terminal?.close();
        await server.stop(true);
      }
    });
  }

  for (const shell of ['powershell.exe', 'pwsh.exe']) {
    test.skipIf(process.platform !== 'win32' || !Bun.which(shell))(`${shell}: report failure without exiting the caller`, async () => {
      let response = '';
      let status = 200;
      let sawHttpsTunnel = false;
      // Neither URL has an origin server: both requests must reach this proxy.
      const origin = 'http://kanade.invalid';
      const proxy = createServer(socket => {
        let request = '';
        socket.on('data', data => {
          request += data.toString();
          if (!request.includes('\r\n\r\n')) return;
          if (request.startsWith('CONNECT kanade.invalid:443 ')) {
            sawHttpsTunnel = true;
            socket.end('HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n');
            return;
          }
          const url = request.split(' ', 2)[1];
          const archive = url === `${origin}/archive`;
          const body = archive ? 'archive from proxy' : response;
          const code = archive ? 200 : status;
          socket.end(`HTTP/1.1 ${code} ${code === 200 ? 'OK' : 'Unauthorized'}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: ${Buffer.byteLength(body)}\r\nConnection: close\r\n\r\n${body}`);
        });
      });
      proxy.listen(0, '127.0.0.1');
      await once(proxy, 'listening');
      const run = (script: string, encoded = false, env?: NodeJS.ProcessEnv) => {
        const child = Bun.spawn(
          [
            shell, '-NoProfile', '-NonInteractive',
            encoded ? '-EncodedCommand' : '-c',
            encoded ? Buffer.from(script, 'utf16le').toString('base64') : script,
          ],
          { stdin: 'ignore', stdout: 'pipe', stderr: 'pipe', env },
        );
        return Promise.all([
          child.exited,
          new Response(child.stdout).text(),
          new Response(child.stderr).text(),
        ]);
      };
      try {
        const address = proxy.address();
        if (!address || typeof address === 'string') throw new Error('Expected a TCP listener');
        const proxyUrl = `http://127.0.0.1:${address.port}`;
        const launcher = oneLiner('windows', origin, 'test');
        const command = `$fixtureProxy = [uri]'${proxyUrl}'; $PSDefaultParameterValues['Invoke-RestMethod:Proxy'] = $fixtureProxy; $PSDefaultParameterValues['Invoke-WebRequest:Proxy'] = { $fixtureProxy }; ${launcher}`;
        const archiveDownload = `if ((Invoke-WebRequest -UseBasicParsing -ErrorAction Stop '${origin}/archive').Content -ne 'archive from proxy') { $KanadeResult.ExitCode = 89; return }`;
        const served = (body: string, code: number) => `param([hashtable]$KanadeResult)\n${body}\n$KanadeResult.ExitCode = ${code}\n# kanade-installer-result-v1\n`;
        for (const [body, httpStatus, expected] of [
          [`if ('確認'[0] -ne [char]0x78BA) { $KanadeResult.ExitCode = 87; return }\n${archiveDownload}\nWrite-Host 'installed'`, 200, 0],
          ["Write-Host 'connection check failed'", 200, 37],
          ['expired token', 401, 1],
        ] as const) {
          response = httpStatus === 200 ? served(body, expected) : body;
          status = httpStatus;
          const [code, stdout, stderr] = await run(
            `$global:LASTEXITCODE = 24; & { $local:LASTEXITCODE = 23; $PSNativeCommandUseErrorActionPreference = $true; $ErrorActionPreference = 'Stop'; ${command}; Write-Host "Caller still running: $? / $LASTEXITCODE / $PSNativeCommandUseErrorActionPreference / $ErrorActionPreference"; exit $LASTEXITCODE }; exit $LASTEXITCODE`,
            true,
          );
          expect(code).toBe(expected);
          expect(stdout).toContain(`Caller still running: ${expected === 0 ? 'True' : 'False'} / ${expected} / True / Stop`);
          if (httpStatus === 401) expect(stdout).toContain('FAILED: Could not download');
          if (httpStatus === 200) expect(stdout).not.toContain('FAILED: Could not download');
          expect(stdout + stderr).not.toContain('Press Enter');
        }
        status = 200;
        response = "Write-Host 'incomplete script ran'";
        const [standaloneCode, standaloneOut] = await run(command);
        expect(standaloneCode).toBe(1);
        expect(standaloneOut).toContain('FAILED: Could not download');
        expect(standaloneOut).not.toContain('incomplete script ran');

        if (shell === 'pwsh.exe') {
          // Verify an archive download without cmdlet defaults and observe the
          // HTTPS proxy tunnel without adding any trusted test certificates.
          status = 200;
          response = served(`${archiveDownload}\ntry { Invoke-WebRequest -ErrorAction Stop 'https://kanade.invalid/archive' } catch {}\nWrite-Host 'installed via environment proxy'`, 0);
          const [code, stdout] = await run(`${launcher}; exit $LASTEXITCODE`, true, {
            ...process.env, HTTP_PROXY: proxyUrl, HTTPS_PROXY: proxyUrl, ALL_PROXY: '', NO_PROXY: '',
          });
          expect(code).toBe(0);
          expect(stdout).toContain('installed via environment proxy');
          expect(sawHttpsTunnel).toBe(true);
        }
      } finally {
        proxy.close();
      }
    }, 30_000);
  }

  test('origin and token are interpolated verbatim', () => {
    const cmd = oneLiner('windows', 'http://localhost:1420', 'dev');
    expect(cmd).toContain('http://localhost:1420/api/agents/installer.ps1');
    expect(cmd).toContain("'Bearer dev'");
  });
});

// The download URL: Windows is the bare ZIP endpoint, Linux carries the
// chosen arch, and macOS is Apple Silicon only — it always asks for
// aarch64 whatever arch state lingers (Intel Macs are unsupported).

describe('installerUrl', () => {
  test('windows: bare endpoint, arch ignored', () => {
    expect(installerUrl('windows', 'aarch64')).toBe('/api/agents/installer');
  });

  test('linux: honours the chosen arch', () => {
    expect(installerUrl('linux', 'x86_64')).toBe('/api/agents/installer?os=linux&arch=x86_64');
    expect(installerUrl('linux', 'aarch64')).toBe('/api/agents/installer?os=linux&arch=aarch64');
  });

  test('macos: always aarch64, never x86_64', () => {
    expect(installerUrl('macos', 'x86_64')).toBe('/api/agents/installer?os=macos&arch=aarch64');
    expect(installerUrl('macos', 'aarch64')).toBe('/api/agents/installer?os=macos&arch=aarch64');
  });
});

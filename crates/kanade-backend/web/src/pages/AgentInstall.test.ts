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

  test('linux: single quotes in the token are shell-escaped', () => {
    expect(oneLiner('linux', 'https://k', "it's")).toContain(`'it'\\''s'`);
  });

  test('linux: double quotes and backslashes are escaped for the curl config', () => {
    // `\` → `\\` then `"` → `\"` (the same rules render_installer_sh uses).
    expect(oneLiner('linux', 'https://k', 'we"ird\\tok')).toContain('we\\"ird\\\\tok');
  });

  test('macos and linux share the installer command', () => {
    expect(oneLiner('macos', 'https://kanade.example', 'tok123')).toBe(
      oneLiner('linux', 'https://kanade.example', 'tok123'),
    );
  });

  test.skipIf(process.platform === 'win32')('unix: reject a close-delimited truncation before sudo', async () => {
    let script = '#!/bin/sh\n';
    const server = createServer(socket => {
      socket.once('data', () => socket.end(`HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n${script}`));
    });
    server.listen(0, '127.0.0.1');
    await once(server, 'listening');
    try {
      const address = server.address();
      if (!address || typeof address === 'string') throw new Error('Expected a TCP listener');
      const command = oneLiner('linux', `http://127.0.0.1:${address.port}`, 'test');
      const run = async () => {
        const child = Bun.spawn(
          ['bash', '-c', `sudo() { echo invoked-sudo; "$@"; }; export -f sudo; ${command}`],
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

      script += 'echo installed\n# kanade-installer-complete\n';
      const [completeCode, completeOut] = await run();
      expect(completeCode).toBe(0);
      expect(completeOut).toContain('installed');

      script = '#!/bin/sh\nexit 37\n# kanade-installer-complete\n';
      const [installCode, , installErr] = await run();
      expect(installCode).toBe(37);
      expect(installErr).toContain('exited with code 37');
    } finally {
      server.close();
    }
  });

  test.skipIf(process.platform !== 'win32')('windows: retain exit codes without prompting', async () => {
    const command = oneLiner('windows', 'https://kanade.example', 'test');
    for (const [response, expected] of [
      ["'Write-Host installed'", 0],
      ["'exit 37'", 37],
      ["throw 'download failed'", 1],
    ] as const) {
      const script = `
        cmd.exe /c exit 23
        function Invoke-RestMethod { ${response} }
        function Read-Host { Write-Host 'unexpected prompt' }
        ${command}
        Write-Host 'Caller still running'
        exit $LASTEXITCODE
      `;
      const encoded = Buffer.from(script, 'utf16le').toString('base64');
      const child = Bun.spawn(
        ['powershell.exe', '-NoProfile', '-NonInteractive', '-EncodedCommand', encoded],
        { stdin: 'ignore', stdout: 'pipe', stderr: 'pipe' },
      );
      const [code, stdout, stderr] = await Promise.all([
        child.exited,
        new Response(child.stdout).text(),
        new Response(child.stderr).text(),
      ]);
      expect(code).toBe(expected);
      if (expected === 1) expect(stdout).toContain('Caller still running');
      expect(stdout + stderr).not.toContain('unexpected prompt');
      expect(stderr).not.toContain('S="Error"');
    }
  }, 20_000);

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

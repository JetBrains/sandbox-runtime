import { afterEach, beforeEach, describe, expect, it, spyOn } from 'bun:test'
import * as child_process from 'node:child_process'
import { EventEmitter } from 'node:events'
import * as http from 'node:http'
import {
  copyFileSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from 'node:fs'
import { homedir, tmpdir } from 'node:os'
import { join } from 'node:path'
import type { AddressInfo } from 'node:net'
import { isWindows } from '../helpers/platform.js'
import { SandboxManager } from '../../src/sandbox/sandbox-manager.js'
import { SandboxRuntimeConfigSchema } from '../../src/sandbox/sandbox-config.js'
import * as platform from '../../src/utils/platform.js'
import * as winUtils from '../../src/sandbox/windows-sandbox-utils.js'
import {
  DEFAULT_WINDOWS_PROXY_PORT_RANGE,
  SRT_WIN_DISPATCH_ARG1,
  SRT_WIN_EXIT_WFP_NOT_INSTALLED,
  VENDORED_SRT_WIN_EXE,
  WINDOWS_SRT_WIN_CAPABILITIES,
  WindowsSandboxError,
  checkWindowsDependencies,
  checkWindowsDependenciesAsync,
  getColocatedSrtWinExe,
  installWindowsSandbox,
  interpretWindowsWfpVerify,
  parseWindowsSandboxError,
  resolveSrtWin,
} from '../../src/sandbox/windows-sandbox-utils.js'

const ALL_CAPS = Object.values(WINDOWS_SRT_WIN_CAPABILITIES)

describe('Phase 1 Windows sandbox (all platforms)', () => {
  it('WindowsConfigSchema accepts optional srtWin.path and windows.binShell', () => {
    const parsed = SandboxRuntimeConfigSchema.safeParse({
      network: { allowedDomains: [], deniedDomains: [], unrestricted: true },
      filesystem: { denyRead: [], allowWrite: ['.'], denyWrite: [] },
      windows: {
        srtWin: {},
        binShell: 'C:\\Program Files\\Git\\bin\\bash.exe',
      },
    })
    expect(parsed.success).toBe(true)
    if (parsed.success) {
      expect(parsed.data.windows?.binShell).toBe(
        'C:\\Program Files\\Git\\bin\\bash.exe',
      )
      expect(parsed.data.windows?.srtWin?.path).toBeUndefined()
    }
  })

  it('getColocatedSrtWinExe resolves srt-win.exe beside process.execPath', () => {
    const dir = mkdtempSync(join(tmpdir(), 'srt-coloc-'))
    try {
      const fakeExe = join(dir, 'srt.exe')
      expect(getColocatedSrtWinExe(fakeExe)).toBe(join(dir, 'srt-win.exe'))
    } finally {
      rmSync(dir, { recursive: true, force: true })
    }
  })

  it('installWindowsSandbox rejects conflicting noWfp + allowLoopback / proxyPortRange', () => {
    expect(() =>
      installWindowsSandbox({
        noWfp: true,
        allowLoopback: true,
        srtWin: { exe: process.execPath, prependArgs: [SRT_WIN_DISPATCH_ARG1] },
      }),
    ).toThrow(/noWfp cannot be combined/)

    expect(() =>
      installWindowsSandbox({
        noWfp: true,
        proxyPortRange: [60080, 60089],
        srtWin: { exe: process.execPath, prependArgs: [SRT_WIN_DISPATCH_ARG1] },
      }),
    ).toThrow(/noWfp cannot be combined/)
  })

  it('parseWindowsSandboxError and interpretWindowsWfpVerify surface wfp_not_installed', () => {
    const parsed = parseWindowsSandboxError(
      'srt-win: error: no wfp\n{"code":"wfp_not_installed","message":"installed with --no-wfp"}',
    )
    expect(parsed).toBeInstanceOf(WindowsSandboxError)
    expect(parsed?.code).toBe('wfp_not_installed')
    expect(parsed?.message).toContain('--no-wfp')

    expect(() =>
      interpretWindowsWfpVerify({
        status: SRT_WIN_EXIT_WFP_NOT_INSTALLED,
        stdout: JSON.stringify({
          egress_probe: 'not-run',
          target: '127.0.0.1:55555',
          wfp_mode: 'none',
          wfp_not_installed: true,
          hint: 'installed with --no-wfp',
        }),
        stderr: '',
      }),
    ).toThrow(expect.objectContaining({ code: 'wfp_not_installed' }))
  })

  describe('SandboxManager on Windows (--no-wfp, WFP passthrough, binShell)', () => {
    const SID = 'S-1-5-21-999-1'
    let wfpMode: 'wfp' | 'none'
    let wfpState: 'installed' | 'absent' | 'cannot-read'
    let installedLoopback: boolean
    let aclCalls: { sub: string; argv: string[]; stdin: unknown }[]
    let verifyCalls: unknown[]
    let installArgvs: string[][]
    let spies: { mockRestore(): void }[]
    let workDir: string

    const userJson = () => ({
      user: {
        exists: true,
        sid: SID,
        group_exists: true,
        group_sid: 'S-1-5-21-999-2',
        in_builtin_users: true,
        in_sandbox_group: true,
        hidden_from_logon: true,
      },
      cred_present: true,
      capabilities: ALL_CAPS,
      marker_version: 3,
      setup_version: 3,
      wfp_mode: wfpMode,
      allow_loopback: wfpMode === 'wfp' ? installedLoopback : null,
      real_user_sid: 'S-1-5-21-999-3',
      seclogon: 'ok',
      profile_grant: { state: 'none' },
      persistent_grants: { state: 'none', roots: [] },
      ca_cert_thumb: null,
      ca_cert_pem: null,
    })

    const wfpJson = () => ({
      state: wfpState,
      filters: wfpState === 'installed' ? 12 : 0,
      wfp_mode: wfpMode,
      ...(wfpState === 'installed'
        ? { port_range: [60080, 60089] as [number, number] }
        : {}),
      allow_loopback: wfpMode === 'wfp' ? installedLoopback : false,
      user_sid: wfpState === 'installed' ? SID : undefined,
    })

    const stdoutFor = (argv: readonly string[]): string => {
      if (argv.includes('install')) {
        installArgvs.push([...argv])
        return ''
      }
      if (argv.includes('acl')) {
        const at = argv.indexOf('acl') + 1
        aclCalls.push({
          sub: argv[at],
          argv: argv.slice(at + 1),
          stdin: undefined,
        })
        return '[]'
      }
      if (argv.includes('profile')) {
        return JSON.stringify({
          state: 'none',
          profile: 'C:\\Users\\me',
          list_version: 4,
          extra_exclusions: [],
          extra_inclusions: [],
          exclusions: [],
          ungranted_only: [],
          containers: 0,
          granted: 0,
          files: 0,
          denied: 0,
          capabilities: ALL_CAPS,
        })
      }
      if (argv.includes('user')) return JSON.stringify(userJson())
      if (argv.includes('wfp')) return JSON.stringify(wfpJson())
      if (argv.includes('status')) {
        return JSON.stringify({
          user: userJson(),
          wfp: wfpJson(),
          ambient: { paths: [] },
        })
      }
      return ''
    }

    beforeEach(() => {
      wfpMode = 'none'
      wfpState = 'absent'
      installedLoopback = false
      aclCalls = []
      verifyCalls = []
      installArgvs = []
      workDir = mkdtempSync(join(tmpdir(), 'srt-win-p1-'))
      spies = [
        spyOn(platform, 'getPlatform').mockReturnValue('windows'),
        spyOn(winUtils, 'verifyWindowsWfpEgress').mockImplementation(((
          o: unknown,
        ) => {
          verifyCalls.push(o)
          return Promise.resolve({
            target: '127.0.0.1:50000',
            stderr: '',
            probes: {
              plain: 'blocked',
              anonymous: 'blocked',
              anonymousLoopback: 'blocked',
              denyOnly: 'blocked',
              lowIntegrity: 'blocked',
              lowIntegrityLoopback: 'blocked',
              untrustedIntegrity: 'blocked',
              untrustedIntegrityLoopback: 'blocked',
            },
            residuals: [],
            warnings: [],
          })
          // eslint-disable-next-line @typescript-eslint/no-explicit-any
        }) as any),
        spyOn(child_process, 'spawn').mockImplementation(((
          _exe: string,
          argv: readonly string[],
        ) => {
          const mkStream = () => {
            const s = new EventEmitter() as EventEmitter & {
              setEncoding(e: string): typeof s
              end(d?: string): void
            }
            s.setEncoding = () => s
            s.end = () => {}
            return s
          }
          const child = Object.assign(new EventEmitter(), {
            stdout: mkStream(),
            stderr: mkStream(),
            stdin: mkStream(),
            kill: () => true,
          })
          setImmediate(() => {
            child.stdout.emit('data', stdoutFor(argv))
            child.emit('close', 0, null)
          })
          return child
          // eslint-disable-next-line @typescript-eslint/no-explicit-any
        }) as any),
        spyOn(child_process, 'spawnSync').mockImplementation(((
          _exe: string,
          argv: readonly string[],
        ) => {
          return {
            status: 0,
            stdout: stdoutFor(argv),
            stderr: '',
            error: null,
          }
          // eslint-disable-next-line @typescript-eslint/no-explicit-any
        }) as any),
      ]
    })

    afterEach(async () => {
      await SandboxManager.reset()
      for (const s of spies) s.mockRestore()
      rmSync(workDir, { recursive: true, force: true })
    })

    it('installWindowsSandbox({ noWfp: true }) passes --no-wfp and reads back wfpMode=none', () => {
      const res = installWindowsSandbox({
        noWfp: true,
        skipProfileGrant: true,
        srtWin: resolveSrtWin({ path: process.execPath }),
      })
      expect(installArgvs).toHaveLength(1)
      expect(installArgvs[0]).toContain('--no-wfp')
      expect(res.user.wfpMode).toBe('none')
      expect(res.wfp.wfpMode).toBe('none')
    })

    it('wfp_mode=none + network.unrestricted: true skips proxy and WFP verify while enforcing ACLs + write-restricted token', async () => {
      wfpMode = 'none'
      wfpState = 'absent'

      const syncDeps = checkWindowsDependencies({
        unrestrictedNetwork: true,
        srtWin: resolveSrtWin({ path: process.execPath }),
      })
      expect(syncDeps.errors).toEqual([])
      const asyncDeps = await checkWindowsDependenciesAsync({
        unrestrictedNetwork: true,
        srtWin: resolveSrtWin({ path: process.execPath }),
      })
      expect(asyncDeps.errors).toEqual([])

      await SandboxManager.initialize({
        network: { allowedDomains: [], deniedDomains: [], unrestricted: true },
        filesystem: {
          denyRead: [],
          allowWrite: [workDir],
          denyWrite: [],
        },
        windows: {
          srtWin: { path: process.execPath },
          binShell: 'C:\\Program Files\\Git\\bin\\bash.exe',
        },
      })

      expect(SandboxManager.getProxyPort()).toBeUndefined()
      expect(SandboxManager.getSocksProxyPort()).toBeUndefined()
      expect(verifyCalls).toHaveLength(0)
      expect(aclCalls.map(c => c.sub)).toEqual(['grant'])

      const { argv } = await SandboxManager.wrapWithSandboxArgv('echo hello')
      expect(argv).toContain('--write-restricted-token')
      expect(argv).toContain('--unrestricted-network')
      expect(argv).not.toContain('--allow-loopback')
      const envArgs = argv.filter((_, i) => argv[i - 1] === '--env')
      expect(envArgs.some(e => /^https?_proxy=/i.test(e))).toBe(false)
      const dashIdx = argv.indexOf('--')
      expect(argv.slice(dashIdx + 1)).toEqual([
        'C:\\Program Files\\Git\\bin\\bash.exe',
        '-c',
        'echo hello',
      ])

      // Per-call binShell overrides windows.binShell
      const { argv: psArgv } = await SandboxManager.wrapWithSandboxArgv(
        'Write-Output ok',
        'powershell',
      )
      const psDash = psArgv.indexOf('--')
      expect(psArgv[psDash + 1].toLowerCase()).toEndWith('powershell.exe')
      expect(psArgv.slice(psDash + 2)).toEqual([
        '-NoProfile',
        '-Command',
        'Write-Output ok',
      ])
    })

    it('wfp_mode=none + network.unrestricted: false fails closed with wfp_not_installed', async () => {
      wfpMode = 'none'
      wfpState = 'cannot-read'

      const deps = checkWindowsDependencies({
        unrestrictedNetwork: false,
        srtWin: resolveSrtWin({ path: process.execPath }),
      })
      expect(deps.wfpNotInstalled).toContain('--no-wfp')

      let caught: unknown
      try {
        await SandboxManager.initialize({
          network: {
            allowedDomains: ['example.com'],
            deniedDomains: [],
            unrestricted: false,
          },
          filesystem: {
            denyRead: [],
            allowWrite: [workDir],
            denyWrite: [],
          },
          windows: { srtWin: { path: process.execPath } },
        })
      } catch (e) {
        caught = e
      }
      expect(caught).toBeInstanceOf(WindowsSandboxError)
      expect((caught as WindowsSandboxError).code).toBe('wfp_not_installed')
      expect(aclCalls).toHaveLength(0)
    })

    it('wfp_mode=wfp + network.unrestricted: true runs local HTTP/SOCKS proxy in allow-all passthrough mode', async () => {
      wfpMode = 'wfp'
      wfpState = 'installed'
      installedLoopback = true

      // Start a real local HTTP server to prove the passthrough proxy routes traffic!
      const upstream = http.createServer((_req, res) => {
        res.writeHead(200, { 'content-type': 'text/plain' })
        res.end('passthrough-ok')
      })
      await new Promise<void>(resolve =>
        upstream.listen(0, '127.0.0.1', () => resolve()),
      )
      const upstreamPort = (upstream.address() as AddressInfo).port

      try {
        await SandboxManager.initialize({
          network: {
            // Empty allowlist + allowLocalBinding omitted (differs from installedLoopback=true),
            // yet unrestricted: true must succeed and allow all non-denied hosts!
            allowedDomains: [],
            deniedDomains: ['blocked.invalid'],
            unrestricted: true,
          },
          filesystem: {
            denyRead: [],
            allowWrite: [workDir],
            denyWrite: [],
          },
          windows: { srtWin: { path: process.execPath } },
        })

        const proxyPort = SandboxManager.getProxyPort()
        expect(proxyPort).toBeDefined()
        expect(proxyPort!).toBeGreaterThanOrEqual(
          DEFAULT_WINDOWS_PROXY_PORT_RANGE[0],
        )
        expect(proxyPort!).toBeLessThanOrEqual(
          DEFAULT_WINDOWS_PROXY_PORT_RANGE[1],
        )
        expect(verifyCalls).toHaveLength(0)

        const { argv } = await SandboxManager.wrapWithSandboxArgv('curl test')
        expect(argv).toContain('--unrestricted-network')
        expect(argv).toContain('--allow-loopback')
        const envArgs = argv.filter((_, i) => argv[i - 1] === '--env')
        const httpProxyEntry = envArgs.find(e => e.startsWith('http_proxy='))
        expect(httpProxyEntry).toBeDefined()
        const proxyUrl = new URL(httpProxyEntry!.slice('http_proxy='.length))

        // Make a real HTTP proxy request with Proxy-Authorization through the mux proxy!
        const auth = Buffer.from(
          `${decodeURIComponent(proxyUrl.username)}:${decodeURIComponent(proxyUrl.password)}`,
        ).toString('base64')
        const body = await new Promise<{ statusCode?: number; text: string }>(
          (resolve, reject) => {
            const req = http.request(
              {
                host: '127.0.0.1',
                port: proxyPort,
                method: 'GET',
                path: `http://127.0.0.1:${upstreamPort}/hello`,
                headers: {
                  Host: `127.0.0.1:${upstreamPort}`,
                  'Proxy-Authorization': `Basic ${auth}`,
                },
              },
              res => {
                let data = ''
                res.setEncoding('utf8')
                res.on('data', chunk => (data += chunk))
                res.on('end', () =>
                  resolve({ statusCode: res.statusCode, text: data }),
                )
              },
            )
            req.on('error', reject)
            req.end()
          },
        )
        expect(body.statusCode).toBe(200)
        expect(body.text).toBe('passthrough-ok')
      } finally {
        await new Promise<void>(resolve => upstream.close(() => resolve()))
      }
    })
  })
})

describe.if(isWindows)(
  'Standalone compiled srt.exe under %USERPROFILE% (Windows)',
  () => {
    it('discovers co-located srt-win.exe beside srt.exe under %USERPROFILE% when VENDORED_SRT_WIN_EXE does not exist in B:\\~BUN\\root', () => {
      expect(existsSync(VENDORED_SRT_WIN_EXE)).toBe(true)
      const baseDir = join(
        homedir(),
        `.srt-standalone-test-${process.pid}-${Date.now()}`,
        'runtime',
        'bin',
      )
      mkdirSync(baseDir, { recursive: true })
      try {
        const srtExe = join(baseDir, 'srt.exe')
        const srtWinExe = join(baseDir, 'srt-win.exe')
        const compile = child_process.spawnSync(
          process.execPath,
          ['build', '--compile', 'src/cli.ts', '--outfile', srtExe],
          {
            cwd: join(import.meta.dir, '../..'),
            encoding: 'utf8',
            timeout: 60_000,
          },
        )
        expect(compile.status).toBe(0)
        expect(existsSync(srtExe)).toBe(true)

        // 1. Without co-located srt-win.exe: standalone srt.exe must NOT find repo vendor,
        //    proving B:\~BUN\root\... has no vendor/srt-win and co-located lookup is active.
        const missingRun = child_process.spawnSync(
          srtExe,
          ['windows-status', '--json'],
          {
            cwd: tmpdir(),
            encoding: 'utf8',
            timeout: 15_000,
          },
        )
        expect(missingRun.status).toBe(1)
        expect(missingRun.stderr).toContain('srt-win.exe not found')
        expect(missingRun.stderr).toContain(srtWinExe)

        // 2. Copy srt-win.exe beside srt.exe under %USERPROFILE%\...\bin:
        copyFileSync(VENDORED_SRT_WIN_EXE, srtWinExe)
        const statusRun = child_process.spawnSync(
          srtExe,
          ['windows-status', '--json'],
          {
            cwd: tmpdir(),
            encoding: 'utf8',
            timeout: 15_000,
          },
        )
        expect([0, 3]).toContain(statusRun.status!)
        const parsed = JSON.parse(statusRun.stdout.trim()) as {
          installed: boolean
          srtWinExe: string
          wfpMode: string | null
        }
        expect(parsed.srtWinExe.toLowerCase()).toBe(srtWinExe.toLowerCase())
        expect(typeof parsed.installed).toBe('boolean')

        // 3. Verify CLI flags on windows-install and default command
        const installHelp = child_process.spawnSync(
          srtExe,
          ['windows-install', '--help'],
          { encoding: 'utf8', timeout: 10_000 },
        )
        expect(installHelp.status).toBe(0)
        expect(installHelp.stdout).toContain('--no-wfp')
        expect(installHelp.stdout).toContain('--grant-profile-read')
        expect(installHelp.stdout).toContain('--elevate')

        const mainHelp = child_process.spawnSync(srtExe, ['--help'], {
          encoding: 'utf8',
          timeout: 10_000,
        })
        expect(mainHelp.status).toBe(0)
        expect(mainHelp.stdout).toContain('--bin-shell <shell>')
        expect(mainHelp.stdout).toContain('--unrestricted-network')
        expect(mainHelp.stdout).toContain('windows-status')

        // 4. Verify `srt.exe windows-install --no-wfp --skip-profile-grant --elevate`
        //    actually forwards `--no-wfp` to the co-located `srt-win.exe` (Commander `--no-*` regression guard!)
        const logFile = join(baseDir, 'mock-srt-win-calls.jsonl')
        const mockSrc = join(baseDir, 'mock-srt-win.ts')
        writeFileSync(
          mockSrc,
          `import { appendFileSync } from 'node:fs';
const args = process.argv.slice(2);
appendFileSync(${JSON.stringify(logFile)}, JSON.stringify(args) + '\\n');
const userObj = {
  user: { exists: true, sid: 'S-1-5-21-1-1', group_exists: true, group_sid: 'S-1-5-21-1-2', in_builtin_users: true, in_sandbox_group: true, hidden_from_logon: true },
  cred_present: true, marker_version: 3, setup_version: 3, wfp_mode: 'none', allow_loopback: null,
  real_user_sid: 'S-1-5-21-1-3', seclogon: 'ok', profile_grant: { state: 'none' }, persistent_grants: { state: 'none', roots: [] },
  capabilities: ${JSON.stringify(ALL_CAPS)}
};
const wfpObj = { state: 'absent', filters: 0, wfp_mode: 'none', allow_loopback: false };
if (args.includes('user') && args.includes('status')) {
  console.log(JSON.stringify(userObj));
} else if (args.includes('wfp') && args.includes('status')) {
  console.log(JSON.stringify(wfpObj));
} else if (args.includes('status')) {
  console.log(JSON.stringify({ user: userObj, wfp: wfpObj, ambient: { paths: [] } }));
}
`,
        )
        const mockCompile = child_process.spawnSync(
          process.execPath,
          ['build', '--compile', mockSrc, '--outfile', srtWinExe],
          { encoding: 'utf8', timeout: 60_000 },
        )
        expect(mockCompile.status).toBe(0)

        const mockInstall = child_process.spawnSync(
          srtExe,
          ['windows-install', '--no-wfp', '--skip-profile-grant', '--elevate'],
          { cwd: tmpdir(), encoding: 'utf8', timeout: 15_000 },
        )
        expect(mockInstall.status).toBe(0)
        expect(mockInstall.stdout).toContain('WFP:   none (--no-wfp')
        const recordedCalls = readFileSync(logFile, 'utf8')
          .trim()
          .split('\n')
          .map(l => JSON.parse(l) as string[])
        expect(recordedCalls[0]).toEqual(['--srt-win', 'install', '--no-wfp'])
      } finally {
        const topDir = join(baseDir, '..', '..')
        rmSync(topDir, { recursive: true, force: true })
      }
    }, 90_000)
  },
)

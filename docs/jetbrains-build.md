# JetBrains builds of srt

This fork exists to ship `srt` inside the JetBrains Junie CLI instead of asking users to
`npm install -g @anthropic-ai/sandbox-runtime`. `.github/workflows/release-junie.yml` compiles
`src/cli.ts` into standalone macOS, Linux and Windows executables with `bun build --compile`, smoke-tests them,
and publishes them as GitHub Release assets. Linux also ships the native `apply-seccomp` helper, and Windows
ships the native `srt-win.exe` helper.
Junie's packaging downloads, verifies and stages them; macOS packaging also signs them.

The functional changes over [`anthropics/sandbox-runtime`](https://github.com/anthropics/sandbox-runtime)
are the `network.unrestricted` / `--unrestricted-network` option (across macOS, Linux and Windows),
executable-relative Linux (`apply-seccomp`) and Windows (`srt-win.exe`) helper discovery, fail-closed
Unix-socket blocking, the opt-in `skipUserNamespace` option, Windows `--no-wfp` setup / `windows-status` /
two-hop `%ProgramData%\sandbox-runtime-runner` staging, and `--bin-shell` / `windows.binShell`, documented in
`MODIFICATIONS`.

---

## Why a separate workflow

`release.yml` is upstream's: its `publish` job runs `npm publish` for `@anthropic-ai/sandbox-runtime`
with upstream's `NPM_TOKEN` and `--provenance`, and it gates on the release tag living on upstream
`main`. Editing it would be both wrong (we must not publish to their npm name) and painful (a conflict
on every upstream merge).

The same reasoning applies to everything else here: `release.yml` and `integration-tests.yml` must stay
**byte-identical to upstream**, and `package.json` `version` is never bumped. Keep the fork's delta at
the changes listed in `MODIFICATIONS` and the JetBrains-only files listed below. Change upstream files
additively (opt-in options, new branches) so upstream merges stay small.

---

## Syncing with upstream

`main` is upstream plus our delta. History is never rewritten: upstream releases come in as merges, and
our own changes land as squash-merged PRs.

- Sync to upstream **release tags**, not to `upstream/main`, so every base is a released version and
  `JB_VERSION` names a real tag.
- Merge the sync PR with **Create a merge commit**, never squash or rebase: a squashed sync drops
  upstream's ancestry and the next sync re-conflicts on everything.
- `git diff <upstream tag> origin/main` shows the complete delta at any time.

The full procedure, including conflict rules, the files to update in the sync PR, backports and repairing
a squashed sync, is the [`sync-upstream`](../.agents/skills/sync-upstream/SKILL.md) skill.

---

## Versioning

The version of record is the `JB_VERSION` file: `<upstream version>-jb.<n>`, currently `0.0.83-jb.2`.

- Bump `<n>` when you rebuild the same upstream version (a workflow fix, a new dependency lockfile).
- Bump the upstream part after merging a new upstream release, and reset `<n>` to 1.
- `package.json` stays untouched, which is why `srt --version` prints upstream's `0.0.83`. Identify a
  build by its asset name and sha256, not by `--version`.

---

## Cutting a release

Releases are cut from `main` only.

```bash
# 1. optional: merge a new upstream release first (see "Syncing with upstream")
# 2. bump the version of record in a PR to main and merge it
echo "0.0.83-jb.2" > JB_VERSION

# 3. tag the merged commit on main and push the tag - the tag is the trigger
git fetch origin
git tag jb-v0.0.83-jb.2 origin/main
git push origin jb-v0.0.83-jb.2
```

The workflow refuses to publish if the tagged commit is not on `main`, if the tag does not equal
`jb-v$(cat JB_VERSION)`, if `scripts/check-modifications.sh`, `npm run build` (`tsc`), `npm test` or
`scripts/collect-third-party-licenses.sh` fail, or if any native platform/architecture smoke test
fails. The `test` job installs `ripgrep` and `zsh` with Homebrew first, the same system dependencies
`integration-tests.yml` installs on its macOS lane.

**Dry run:** trigger `Release (JetBrains)` manually (`workflow_dispatch`). It runs the tests, builds all
six platform/architecture combinations and smoke-tests them, and skips publication on branch refs.

---

## Published assets

For `JB_VERSION=<version>`, tag `jb-v<version>`:

```
srt-<version>-darwin-arm64
srt-<version>-darwin-arm64.sha256
srt-<version>-darwin-x64
srt-<version>-darwin-x64.sha256
srt-<version>-linux-arm64
srt-<version>-linux-arm64.sha256
srt-<version>-linux-x64
srt-<version>-linux-x64.sha256
apply-seccomp-<version>-linux-arm64
apply-seccomp-<version>-linux-arm64.sha256
apply-seccomp-<version>-linux-x64
apply-seccomp-<version>-linux-x64.sha256
srt-<version>-win32-arm64.exe
srt-<version>-win32-arm64.exe.sha256
srt-<version>-win32-x64.exe
srt-<version>-win32-x64.exe.sha256
srt-win-<version>-win32-arm64.exe
srt-win-<version>-win32-arm64.exe.sha256
srt-win-<version>-win32-x64.exe
srt-win-<version>-win32-x64.exe.sha256
LICENSE
MODIFICATIONS
THIRD-PARTY
```

Download URL template:

```
https://github.com/JetBrains/sandbox-runtime/releases/download/jb-v<version>/srt-<version>-<os>-<arch>[.exe]
```

`<arch>` is `arm64` or `x64`; `<os>` is `darwin`, `linux` or `win32`. Linux installs must verify and
rename the matching pair to sibling files `srt` and `apply-seccomp`, both executable. Windows installs
must verify and rename the matching pair to sibling files `srt.exe` and `srt-win.exe`. Discovery uses
the executable's directory, not the working directory. Explicit helper paths and existing npm-package
lookup remain supported. Never mix versions or architectures.

`0.0.71-jb.2` is the first supported Linux standalone release. Earlier external runtimes can silently
disable Unix-socket blocking when the helper is missing and are not an equivalent substitute.

**The `.sha256` format is a contract with Junie's packaging script**: it is the plain output of
`shasum -a 256 <asset-name>` — the digest, two spaces, and the asset file name — so a consumer that
downloads the asset under its published name can verify it with `shasum -a 256 -c <asset>.sha256`. Do
not switch to a bare digest or a different file name.

**The binaries are unsigned by design.** Junie signs and notarizes them as part of its own `junie.app`,
with the `com.apple.security.cs.allow-jit` entitlement bun's JavaScriptCore needs under the hardened
runtime. Signing here would only be thrown away.

---

## Runners

| Architecture | Runner label | Note |
|---|---|---|
| arm64 | `macos-15` | `macos-14` was retired by GitHub Actions. |
| x86-64 | `macos-15-intel` | `macos-13` was retired on 2025-12-04. This is the **last** Intel image GitHub Actions offers, available until **August 2027** — after that the x64 asset needs a different build host (a self-hosted Intel Mac, or cross-compiling and giving up the native smoke test). |
| Linux x86-64 | `ubuntu-24.04` | `bun-linux-x64-baseline`, SSE4.2 CPU target. |
| Linux arm64 | `ubuntu-24.04-arm` | `bun-linux-arm64`, native AArch64. |
| Windows x86-64 | `windows-latest` | `bun-windows-x64-baseline` + `x86_64-pc-windows-msvc` `srt-win.exe`. |
| Windows arm64 | `windows-11-arm` | `bun-windows-arm64` + `aarch64-pc-windows-msvc` `srt-win.exe`. |

Each architecture is built on its own native host on purpose. `bun build --compile --target=...` can
cross-compile, but a cross-compiled binary cannot be executed on the build host, so it could not be
smoke-tested — and an unverified sandbox binary is exactly what must never be published.

`bun` is pinned to `1.4.2`, matching `integration-tests.yml` and `release.yml`.

### Linux compatibility and host policy

The native release gate runs on Ubuntu 24.04 with glibc 2.39 on both architectures. It records the
kernel, libc and actual runner CPU in the build log. The x64 baseline target does not require AVX2;
older CPUs and libc versions are not validated by this gate. Alpine/musl, WSL1 and arbitrary nested
containers are not initial targets. WSL2 still depends on its distribution and host policy.

Runtime dependencies are system `bubblewrap`, `socat`, `ripgrep` and `bash`, even in unrestricted
network mode. On Debian/Ubuntu, an administrator can install the first three with
`sudo apt-get install bubblewrap socat ripgrep`. The runtime does not install dependencies itself.

The host must permit unprivileged user, mount and PID namespaces, including the helper's nested
namespaces. Ubuntu AppArmor or an outer container may deny them. CI runs only its smoke-test process
under a named AppArmor profile allowing user namespaces; it does not disable AppArmor globally or
run privileged Docker. Users should have an administrator review the specific denial and supply a
targeted profile rather than turn off host restrictions.

`network.unrestricted: true` retains the host network. Set it to `false` and configure
`allowedDomains`/`deniedDomains` for proxy-based filtering. Independently,
`network.allowAllUnixSockets: true` permits Unix sockets without the helper; `false` (or omission)
requires working `apply-seccomp` and blocks socket creation. Linux ignores per-path `allowUnixSockets`.
An unavailable or unexecutable helper must reject the command, never downgrade the requested policy.

These are guardrails for wrapped commands, not full isolation: reachable host daemons can act outside
the filesystem and network restrictions. Protected directories and writable caches must already
exist before preparation; Linux mount rules and globs do not protect future nonexistent paths.

---

## Building and testing locally

```bash
npm ci
bun build --compile --target=bun-darwin-arm64 src/cli.ts --outfile srt-local
scripts/smoke-test-srt.sh ./srt-local
```

On a native Linux host with the runtime dependencies plus GCC, `libseccomp-dev`, `python3` and Bun:

```bash
npm ci
npm run build:seccomp
bun build --compile --target=bun-linux-x64-baseline src/cli.ts --outfile srt-local
scripts/smoke-test-srt.sh ./srt-local ./vendor/seccomp/x64/apply-seccomp
```

For native arm64, use target `bun-linux-arm64` and helper directory `arm64`.

Replace the target with `bun-darwin-x64` to cross-compile the Intel binary — but note you cannot run
the smoke test against it on an Apple Silicon host without Rosetta, and CI is the only place both
architectures are natively verified.

Junie's side has a helper that does the same thing and exports the result:
`scripts/fetch-srt.sh --from-source /path/to/this/checkout` in the Junie repo.

Measured, so you do not have to: the arm64 output is ~58-60 MB (~22 MB gzipped), bundles 96 modules and
compiles in well under a second. **Do not add `--minify --bytecode`** — the output gets *bigger*
(61.8 MB).

### What the smoke test asserts

`scripts/smoke-test-srt.sh` takes a path to a binary and checks, in order:

1. `--version` exits 0 and prints something.
2. A write **inside** `filesystem.allowWrite` succeeds.
3. A write **outside** it fails and creates nothing. This is the load-bearing one: a sandbox that
   silently does not sandbox is worse than no sandbox at all.
4. `curl https://example.com` returns 200 with `network.unrestricted: true`, proving the escape hatch
   really bypasses the proxy.
5. A settings file **without** `network.allowedDomains` / `network.deniedDomains` is rejected. Those keys
   are required by the zod schema even when `unrestricted` is set, and Junie's settings writer depends
   on that staying true; if upstream ever relaxes it, this failure is how we find out.

Its work directories live under `$HOME`, not `TMPDIR`, because `srt` grants itself a private `TMPDIR` —
a work directory there would pass assertion 2 even if `allowWrite` were ignored entirely.

Linux additionally checks all four network/socket combinations, non-HTTP unrestricted traffic,
filtered allowed/denied domains, empty allowlists and deny precedence. It verifies protected-directory
create/overwrite/delete/rename failures, relocation with spaces and a different working directory,
missing/non-executable helper rejection without workload execution, and allow-all without a helper.
Missing prerequisites and missing enforcement fail the gate, rather than skip it. Local endpoints
avoid reliance on public services for the Linux checks.

The settings files it writes use the exact shape Junie's `SrtSettingsWriter` produces, so a schema drift
that would break Junie fails here instead of in a packaged build.

---

## Licensing artifacts

| File | Why |
|---|---|
| `LICENSE` | Upstream's verbatim Apache-2.0 (`Copyright 2025 Anthropic`). Apache-2.0 §4(a). |
| `MODIFICATIONS` | States that this is a modified copy, what was changed, which upstream files were modified and where the modified source lives. Apache-2.0 §4(b). Keeping this fork public is what makes it trivially defensible. `scripts/check-modifications.sh` fails when its upstream base, `JB_VERSION` or file list no longer match the history. |
| `THIRD-PARTY` | Generated by `scripts/collect-third-party-licenses.sh`: Bun's own license notice for the exact Bun version (MIT, plus the statically linked JavaScriptCore/WebKit under LGPL-2 with its source and relink instructions, and the other linked libraries), the license texts of `commander`, `zod`, `@pondwader/socks5-server` and `node-forge` (which `bun build --compile` statically inlines into `srt`), and the license texts of all Rust crates (plus the public-domain SQLite 3 amalgamation) statically linked into Windows `srt-win.exe`. `node-forge` is dual BSD-3-Clause/GPL-2.0; JetBrains elects BSD-3-Clause. Multi-licensed Rust crates elect MIT. The script fails when either dependency graph contains an unreviewed package or license. |

For Linux the workflow appends the build hosts' glibc and GCC runtime copyright/license notices and
package versions to `THIRD-PARTY`: `apply-seccomp` statically links libc and compiler runtime code.
The helper source and rebuild recipe are `vendor/seccomp-src/` and `vendor/seccomp/build.ts` in this
release tag; distribution source packages are available from Ubuntu's glibc and gcc-13 source archives.
`libseccomp` is used by the build-time filter generator, not linked into the shipped helper.
Shipping products must retain these notices and satisfy applicable static-linking/source and
relinking obligations, as well as the existing Bun/JavaScriptCore legal review below.

`THIRD-PARTY` is generated, not committed — the workflow rebuilds it in the `publish` job and uploads it
as a release asset. Upstream has no `NOTICE` file, so Apache-2.0 §4(d) does not apply.
`.github/workflows/jetbrains-checks.yml` runs both licensing scripts on every PR, so an upstream sync
cannot leave them stale.

Two things this does **not** cover, both tracked on the Junie side:

- Bun statically links **JavaScriptCore (LGPL-2)** into every `--compile` output. `THIRD-PARTY` carries
  Bun's notice with the WebKit source and relink instructions, and we modify neither bun nor WebKit, but
  shipping that inside a signed, notarized, proprietary app needs legal sign-off.
- Apache-2.0 §6 grants no trademark rights: do not market Junie's sandbox as "Anthropic-powered", and do
  not ship this repo's `README.md` (titled "Anthropic Sandbox Runtime") inside the app. The compiled CLI
  itself is brand-neutral — `src/cli.ts` sets `.name('srt')` and prints no Anthropic/Claude strings in
  `--help` or `--version`.

---

## JetBrains-only files in this fork

The Linux runtime changes are in `src/sandbox/generate-seccomp-filter.ts` and
`src/sandbox/linux-sandbox-utils.ts`, with regression coverage in `test/sandbox/seccomp-fail-closed.test.ts`.
Other upstream workflows and the npm package version remain unchanged.

```
JB_VERSION
MODIFICATIONS
.github/workflows/release-junie.yml
.github/workflows/jetbrains-checks.yml
scripts/check-modifications.sh
scripts/smoke-test-srt.sh
scripts/smoke-test-srt-fixture.py
scripts/smoke-test-srt-win.ps1
scripts/collect-third-party-licenses.sh
test/sandbox/windows-phase1.test.ts
docs/jetbrains-build.md
.agents/skills/sync-upstream/SKILL.md
```

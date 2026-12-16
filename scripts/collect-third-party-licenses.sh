#!/bin/bash
# Assembles THIRD-PARTY from the license of the Bun runtime `bun build --compile` embeds and the
# licenses of the npm packages it inlines into the binary. MIT's "all copies or substantial portions"
# clause has no escape hatch, so this file must ship next to the binary. Run it with the same `bun`
# that compiles the release: the Bun notice is taken from that exact version.
#
#   npm ci && scripts/collect-third-party-licenses.sh
set -euo pipefail

cd "$(dirname "$0")/.."

OUTPUT="THIRD-PARTY"
PACKAGES="commander zod @pondwader/socks5-server node-forge"

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

bun build src/cli.ts --target=bun --outdir "${work}/bundle" --metafile="${work}/meta.json" > /dev/null
bundled="$(node -e '
  const inputs = Object.keys(require(process.argv[1]).inputs)
  const names = inputs.map(p => p.match(/.*node_modules\/((?:@[^/]+\/)?[^/]+)\//)?.[1]).filter(Boolean)
  console.log([...new Set(names)].sort().join("\n"))
' "${work}/meta.json")"
declared="$(printf '%s\n' $PACKAGES | sort)"
if [ "$bundled" != "$declared" ]; then
  echo "Error: the binary bundles different npm packages than PACKAGES lists; review their licenses and update PACKAGES:" >&2
  diff <(echo "$declared") <(echo "$bundled") >&2 || true
  exit 1
fi

bun_version="$(bun --version)"
curl -fsSL --retry 3 -o "${work}/bun-LICENSE.md" \
  "https://raw.githubusercontent.com/oven-sh/bun/bun-v${bun_version}/LICENSE.md"

read_field() {
  node -e "process.stdout.write(String(require('./node_modules/$1/package.json').$2 ?? ''))"
}

{
  echo "Third-party components statically included in the srt binary."
  echo
  echo "The binary is produced with 'bun build --compile', which embeds the Bun runtime and inlines the"
  echo "whole reachable module graph. Bun's license notice and the licenses of those modules are"
  echo "reproduced verbatim below."
  echo
  echo "================================================================================"
  echo "Bun ${bun_version} runtime (https://github.com/oven-sh/bun/tree/bun-v${bun_version})"
  echo "================================================================================"
  echo
  cat "${work}/bun-LICENSE.md"
} > "$OUTPUT"

for pkg in $PACKAGES; do
  dir="node_modules/${pkg}"
  [ -d "$dir" ] || { echo "Error: ${dir} is missing; run 'npm ci' first" >&2; exit 1; }

  license_file=""
  for candidate in LICENSE LICENSE.md LICENSE.txt LICENCE license; do
    if [ -f "${dir}/${candidate}" ]; then
      license_file="${dir}/${candidate}"
      break
    fi
  done
  [ -n "$license_file" ] || { echo "Error: no license file found in ${dir}" >&2; exit 1; }

  version="$(read_field "$pkg" version)"
  spdx="$(read_field "$pkg" license)"
  [ -n "$version" ] || { echo "Error: no version in ${dir}/package.json" >&2; exit 1; }

  {
    echo
    echo "================================================================================"
    printf '%s %s — %s\n' "$pkg" "$version" "${spdx:-see license text below}"
    if [ "$pkg" = "node-forge" ]; then
      echo "Dual-licensed; JetBrains elects BSD-3-Clause."
    fi
    echo "================================================================================"
    echo
    cat "$license_file"
  } >> "$OUTPUT"
done

# Collect Rust crates statically linked into the Windows helper `srt-win.exe`
# (vendor/srt-win-src) across x86_64-pc-windows-msvc and aarch64-pc-windows-msvc,
# plus the bundled public-domain SQLite 3 C amalgamation in libsqlite3-sys.
node - "$OUTPUT" <<'NODE'
const { execFileSync } = require('node:child_process')
const fs = require('node:fs')
const path = require('node:path')

const outputPath = process.argv[2]
const ALLOWED_LICENSES = new Set([
  'MIT',
  'MIT OR Apache-2.0',
  'MIT/Apache-2.0',
  'Apache-2.0 OR MIT',
  'Unlicense OR MIT',
  'BSD-2-Clause OR Apache-2.0 OR MIT',
])

const byKey = new Map()
for (const triple of ['x86_64-pc-windows-msvc', 'aarch64-pc-windows-msvc']) {
  const raw = execFileSync(
    'cargo',
    [
      'metadata',
      '--manifest-path',
      'vendor/srt-win-src/Cargo.toml',
      '--locked',
      '--format-version',
      '1',
      '--filter-platform',
      triple,
    ],
    { encoding: 'utf8', maxBuffer: 50 * 1024 * 1024 },
  )
  const meta = JSON.parse(raw)
  const pkgs = new Map(meta.packages.map(p => [p.id, p]))
  const nodes = new Map(meta.resolve.nodes.map(n => [n.id, n]))
  const seen = new Set()
  const queue = [meta.resolve.root]
  while (queue.length > 0) {
    const id = queue.shift()
    if (seen.has(id)) continue
    seen.add(id)
    for (const dep of nodes.get(id).deps) {
      const targetPkg = pkgs.get(dep.pkg)
      const isProcMacro = targetPkg.targets.every(t =>
        t.kind.includes('proc-macro'),
      )
      const isNormal = dep.dep_kinds.some(dk => dk.kind === null)
      if (isNormal && !isProcMacro) {
        queue.push(dep.pkg)
      }
    }
  }
  for (const id of seen) {
    if (id === meta.resolve.root) continue
    const p = pkgs.get(id)
    byKey.set(`${p.name}@${p.version}`, p)
  }
}

const crates = [...byKey.values()].sort((a, b) =>
  a.name === b.name
    ? a.version.localeCompare(b.version)
    : a.name.localeCompare(b.name),
)

const out = [
  '',
  '================================================================================',
  'Windows srt-win.exe static Rust crate dependencies (vendor/srt-win-src)',
  '================================================================================',
  '',
  'The Windows helper binary srt-win.exe statically links the Rust crates below',
  '(resolved from vendor/srt-win-src/Cargo.lock for x86_64-pc-windows-msvc and',
  'aarch64-pc-windows-msvc) and the public-domain SQLite 3 C amalgamation',
  '(https://www.sqlite.org/copyright.html) bundled via libsqlite3-sys.',
]

for (const c of crates) {
  if (!c.license || !ALLOWED_LICENSES.has(c.license)) {
    console.error(
      `Error: unreviewed license '${c.license}' on Rust crate ${c.name} ${c.version}; review and update ALLOWED_LICENSES in scripts/collect-third-party-licenses.sh`,
    )
    process.exit(1)
  }
  const dir = path.dirname(c.manifest_path)
  const files = fs.readdirSync(dir)
  const preferred = [
    'LICENSE-MIT',
    'license-mit',
    'LICENSE',
    'LICENSE.md',
    'LICENSE.txt',
    'COPYING',
  ]
  const chosen = preferred.find(name => files.includes(name))
  if (!chosen) {
    console.error(
      `Error: no license file found for Rust crate ${c.name} ${c.version} in ${dir}`,
    )
    process.exit(1)
  }
  out.push(
    '',
    '================================================================================',
    `${c.name} ${c.version} (Rust crate) — ${c.license}`,
  )
  if (c.license !== 'MIT') {
    out.push('Multi-licensed; JetBrains elects MIT.')
  }
  out.push(
    '================================================================================',
    '',
    fs.readFileSync(path.join(dir, chosen), 'utf8').trimEnd(),
  )
}
out.push('')
fs.appendFileSync(outputPath, out.join('\n'))
console.log(`Appended ${crates.length} Rust crate notices for srt-win.exe`)
NODE

echo "Wrote ${OUTPUT} for: ${PACKAGES} (+ srt-win Rust crates)"

#!/usr/bin/env node

import { randomUUID } from 'node:crypto'
import { spawnSync } from 'node:child_process'
import { existsSync, mkdirSync } from 'node:fs'
import { dirname, resolve } from 'node:path'
import process from 'node:process'
import { fileURLToPath } from 'node:url'

const scriptPath = fileURLToPath(import.meta.url)
const scriptDir = dirname(scriptPath)
const rustDir = dirname(scriptDir)
const repoDir = dirname(rustDir)

function usage() {
  return `Usage: node rust/scripts/build_windows_vm_artifacts.mjs --output-dir <dir> [options]

Build Windows CLI binaries on the win11-dev VM (reachable over the Nostr VPN
mesh — see ~/.claude/CLAUDE.md) and copy the resulting .exe files into a host
output directory.

Options:
  --repo-dir <dir>               Git checkout used for the source archive
  --output-dir <dir>             Host output directory for built .exe files
  --ssh-host <host>              SSH host (default: win11-dev)
  --guest-repo-path <path>       Override the guest repo path used for the build
                                 (default: a new directory for each build)
  -h, --help                     Show this help

Legacy options (accepted, mapped onto the SSH flow):
  --vm-name <name>               Treated as --ssh-host
  --shared-repo-path <path>      Ignored (no longer using Parallels shared folders)
`
}

export function parseArgs(argv) {
  const args = [...argv]
  const options = {
    sourceDir: repoDir,
    outputDir: '',
    sshHost: '',
    guestRepoPath: '',
    help: false,
  }

  for (let index = 0; index < args.length; index += 1) {
    const arg = args[index]
    switch (arg) {
      case '--repo-dir':
        if (!args[index + 1]) throw new Error('Missing --repo-dir value')
        options.sourceDir = resolve(args[++index])
        break
      case '--output-dir':
        options.outputDir = resolve(args[++index] ?? '')
        break
      case '--ssh-host':
      case '--vm-name': // legacy alias
        options.sshHost = args[++index] ?? ''
        break
      case '--guest-repo-path':
        options.guestRepoPath = args[++index] ?? ''
        break
      case '--shared-repo-path': // legacy, ignored
        ++index
        break
      case '--help':
      case '-h':
        options.help = true
        break
      default:
        throw new Error(`Unknown argument: ${arg}`)
    }
  }

  return options
}

function run(command, args, { capture = false, env = {}, input } = {}) {
  const result = spawnSync(command, args, {
    encoding: capture ? 'utf8' : undefined,
    stdio: input
      ? ['pipe', capture ? 'pipe' : 'inherit', capture ? 'pipe' : 'inherit']
      : capture
        ? ['ignore', 'pipe', 'pipe']
        : 'inherit',
    env: { ...process.env, ...env },
    input,
  })

  if (result.error) {
    throw result.error
  }
  if (result.status !== 0) {
    if (capture) {
      const output = [result.stdout, result.stderr].filter(Boolean).join('').trim()
      throw new Error(output || `${command} exited with status ${result.status}`)
    }
    throw new Error(`${command} exited with status ${result.status}`)
  }

  return capture ? result.stdout.trim() : ''
}

function runShellPipe(cmd) {
  const result = spawnSync('bash', ['-o', 'pipefail', '-c', cmd], { stdio: ['ignore', 'inherit', 'inherit'] })
  if (result.status !== 0) {
    throw new Error(`shell pipe failed (exit ${result.status}): ${cmd}`)
  }
}

function shQuote(value) {
  return `'${String(value).replace(/'/g, `'"'"'`)}'`
}

function psQuote(value) {
  return `'${String(value).replace(/'/g, "''")}'`
}

function encodePowerShellScript(script) {
  return Buffer.from(script, 'utf16le').toString('base64')
}

function runRemotePowerShell(host, script, { capture = false } = {}) {
  const encoded = encodePowerShellScript(script)
  return run('ssh', [host, 'powershell.exe', '-NoProfile', '-EncodedCommand', encoded], { capture })
}

/// Build the PowerShell script that runs on win11-dev. Mirrors the old
/// cmd-batch but uses bsdtar's stdin extract — the source archive is piped
/// in over SSH, no shared folders are involved.
export function windowsBuildScriptLines({ guestRepoPath }) {
  const guestRepoValue = guestRepoPath || 'C:\\src\\hashtree'
  return [
    '$ErrorActionPreference = "Stop"',
    `$guestRepo = '${guestRepoValue.replace(/'/g, "''")}'`,
    '$guestParent = Split-Path $guestRepo',
    'New-Item -ItemType Directory -Force -Path $guestParent | Out-Null',
    'if (Test-Path $guestRepo) { throw "Guest directory already exists" }',
    'New-Item -ItemType Directory -Force -Path $guestRepo | Out-Null',
    '$vswhere = Join-Path ${env:ProgramFiles(x86)} "Microsoft Visual Studio\\Installer\\vswhere.exe"',
    'if (-not (Test-Path $vswhere)) { throw "vswhere.exe not found at $vswhere" }',
    "$vsInstall = (& $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath 2>$null | Select-Object -First 1)",
    'if (-not $vsInstall) { throw "VS x64 toolchain not found via vswhere" }',
    '$vsDevCmd = Join-Path $vsInstall "Common7\\Tools\\VsDevCmd.bat"',
    'if (-not (Test-Path $vsDevCmd)) { throw "VsDevCmd.bat not found at $vsDevCmd" }',
    '$envOutput = cmd /d /s /c "call `"$vsDevCmd`" -arch=amd64 -host_arch=amd64 >nul && set"',
    'foreach ($line in $envOutput) {',
    '  if ($line -match "^([^=]+)=(.*)$") { Set-Item -Path ("Env:\\" + $matches[1]) -Value $matches[2] }',
    '}',
  ]
}

export function buildWindowsVmArtifacts({
  sourceDir = repoDir,
  outputDir,
  sshHost = '',
  guestRepoPath = '',
}) {
  if (!outputDir) {
    throw new Error('Missing --output-dir')
  }

  const host = sshHost || process.env.HASHTREE_WINDOWS_SSH_HOST || 'win11-dev'
  const guestRepo =
    guestRepoPath || process.env.HASHTREE_WINDOWS_GUEST_REPO_PATH || 'C:\\src\\hashtree-' + randomUUID()
  const guestRepoForward = guestRepo.replace(/\\/g, '/')

  if (!existsSync(resolve(sourceDir, 'rust'))) {
    throw new Error(`Expected ${sourceDir} to contain a rust workspace directory.`)
  }

  const resolvedOutputDir = resolve(outputDir)
  mkdirSync(resolvedOutputDir, { recursive: true })

  // 1. Refuse to overwrite any existing guest checkout.
  runRemotePowerShell(
    host,
    `
$ErrorActionPreference = 'Stop'
$guestRepo = ${psQuote(guestRepo)}
$guestParent = Split-Path $guestRepo
New-Item -ItemType Directory -Force -Path $guestParent | Out-Null
if (Test-Path $guestRepo) { throw "Guest directory already exists" }
New-Item -ItemType Directory -Force -Path $guestRepo | Out-Null
`,
  )

  // 2. Push the self-contained Rust workspace via tar over SSH.
  runShellPipe(
    `git -C ${shQuote(sourceDir)} archive --format=tar HEAD ` +
      `| ssh ${shQuote(host)} tar -xf - -C ${shQuote(guestRepoForward)}`,
  )

  // 3. Build inside MSVC environment and stage outputs into a guest dir.
  const guestOutDir = `${guestRepo}\\dist\\windows-out`
  const guestOutForward = guestOutDir.replace(/\\/g, '/')
  runRemotePowerShell(
    host,
    `
$ErrorActionPreference = 'Stop'
$guestRepo = ${psQuote(guestRepo)}
$guestOut = ${psQuote(guestOutDir)}
New-Item -ItemType Directory -Force -Path $guestOut | Out-Null

$vswhere = Join-Path \${env:ProgramFiles(x86)} 'Microsoft Visual Studio\\Installer\\vswhere.exe'
if (-not (Test-Path $vswhere)) { throw "vswhere.exe not found at $vswhere" }
$vsInstall = (& $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath 2>$null | Select-Object -First 1)
if (-not $vsInstall) { throw "VS x64 toolchain not found via vswhere" }
$vsDevCmd = Join-Path $vsInstall 'Common7\\Tools\\VsDevCmd.bat'
if (-not (Test-Path $vsDevCmd)) { throw "VsDevCmd.bat not found at $vsDevCmd" }
$envLines = cmd /d /s /c ('call "' + $vsDevCmd + '" -arch=amd64 -host_arch=amd64 >nul && set')
if ($LASTEXITCODE -ne 0) { throw "Windows SDK setup failed" }
foreach ($line in $envLines) {
  if ($line -match '^([^=]+)=(.*)$') { Set-Item -Path ('Env:\\' + $matches[1]) -Value $matches[2] }
}

$osInfo = Get-ItemProperty 'HKLM:\\SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion'
@{
    msvc_tools_version = $env:VCToolsVersion
    windows_sdk_version = $env:WindowsSDKVersion.TrimEnd('\\')
    visual_studio_version = (& $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationVersion)
    windows_build = "$($osInfo.CurrentBuildNumber).$($osInfo.UBR)"
} | ConvertTo-Json | Set-Content -Encoding UTF8 (Join-Path $guestOut 'windows-sdk.json')

Set-Location (Join-Path $guestRepo 'rust')
$env:CARGO_NET_GIT_FETCH_WITH_CLI = 'false'
$env:RUSTUP_TOOLCHAIN = (Get-Content release-inputs.json -Raw | ConvertFrom-Json).rust_version
cargo build --release --locked --target x86_64-pc-windows-msvc -p hashtree-cli --features hashtree-cli/fips-webrtc
if ($LASTEXITCODE -ne 0) { throw "htree build failed" }
cargo build --release --locked --target x86_64-pc-windows-msvc -p hashtree-cashu-cli --bin htree-cashu
if ($LASTEXITCODE -ne 0) { throw "htree-cashu build failed" }

$releaseDir = Join-Path $guestRepo 'rust\\target\\x86_64-pc-windows-msvc\\release'
& pwsh.exe -NoProfile -File scripts/smoke_release_webrtc_windows.ps1 -BinaryPath (Join-Path $releaseDir 'htree.exe')
if ($LASTEXITCODE -ne 0) { throw "Windows WebRTC smoke failed" }
foreach ($name in @('htree.exe', 'htree-cashu.exe', 'git-remote-htree.exe')) {
  Copy-Item -Force (Join-Path $releaseDir $name) (Join-Path $guestOut $name)
}
`,
  )

  // 4. Pull artifacts back.
  runShellPipe(
    `ssh ${shQuote(host)} tar -cf - -C ${shQuote(guestOutForward)} . ` +
      `| tar -xf - -C ${shQuote(resolvedOutputDir)}`,
  )

  return {
    outputDir: resolvedOutputDir,
    sshHost: host,
    guestRepoPath: guestRepo,
  }
}

function main() {
  const options = parseArgs(process.argv.slice(2))
  if (options.help) {
    console.log(usage())
    return
  }
  if (!options.outputDir) {
    throw new Error('Missing --output-dir')
  }

  const result = buildWindowsVmArtifacts(options)
  console.log(`Built Windows CLI artifacts in ${result.outputDir} via ssh ${result.sshHost}.`)
}

if (process.argv[1] === scriptPath) {
  try {
    main()
  } catch (error) {
    console.error(error instanceof Error ? error.message : String(error))
    process.exit(1)
  }
}

[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'
function Get-Sha256([string]$Path) {
    $algorithm = [Security.Cryptography.SHA256]::Create()
    try {
        $stream = [IO.File]::OpenRead($Path)
        try {
            [BitConverter]::ToString($algorithm.ComputeHash($stream)).Replace('-', '').ToLowerInvariant()
        }
        finally {
            $stream.Dispose()
        }
    }
    finally {
        $algorithm.Dispose()
    }
}
$project = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
Push-Location $project
try {
    & npm.cmd run build
    if ($LASTEXITCODE -ne 0) { throw 'Frontend build failed.' }

    $target = 'x86_64-pc-windows-msvc'
    $env:CARGO_TARGET_DIR = Join-Path $project 'src-tauri/target'
    & cargo build --locked --release --manifest-path src-tauri/Cargo.toml --target $target --features custom-protocol --bin yo-desk
    if ($LASTEXITCODE -ne 0) { throw 'Desktop build failed.' }

    $output = Join-Path $project 'release'
    New-Item -ItemType Directory -Path $output -Force | Out-Null
    $exe = Join-Path $env:CARGO_TARGET_DIR "$target/release/yo-desk.exe"
    $zip = Join-Path $output 'yo-desk-win-x64.zip'
    # Explicit public allowlist: Git ignore rules do not apply to Compress-Archive.
    $publicFiles = @($exe, (Join-Path $project 'README.md'), (Join-Path $project 'README.zh-CN.md'), (Join-Path $project 'LICENSE'))
    Compress-Archive -LiteralPath $publicFiles -DestinationPath $zip -Force
    Write-Output "$zip ($(Get-Sha256 $zip))"
}
finally {
    Pop-Location
}

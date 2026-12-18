# Rebuild the Windows MCP server without embedding local absolute paths.
$ErrorActionPreference = "Stop"
$previousFlags = $env:CARGO_ENCODED_RUSTFLAGS
$project = Split-Path -Parent $PSScriptRoot
$plugin = Join-Path $project 'plugins/quixel-megascans/bin'
try {
    $env:CARGO_ENCODED_RUSTFLAGS = @("--remap-path-prefix=$HOME=home", "--remap-path-prefix=$project=.") -join [char]31
    cargo build --manifest-path "$PSScriptRoot/Cargo.toml" --release --locked
    if ($LASTEXITCODE -ne 0) { throw "Native build failed" }
    New-Item -ItemType Directory -Path $plugin -Force | Out-Null
    Copy-Item -LiteralPath "$PSScriptRoot/target/release/quixel-megascans-mcp.exe" -Destination $plugin
} finally {
    $env:CARGO_ENCODED_RUSTFLAGS = $previousFlags
}


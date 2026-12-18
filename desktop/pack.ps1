# Build a Claude Desktop extension from the same files used by the other clients.
[CmdletBinding()]
param([string]$OutputDirectory = (Join-Path $PSScriptRoot 'dist'))

$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.IO.Compression.FileSystem
$manifest = Get-Content -LiteralPath (Join-Path $PSScriptRoot 'manifest.json') -Raw | ConvertFrom-Json
$root = Split-Path -Parent $PSScriptRoot
$plugin = Join-Path $root 'plugins/quixel-megascans'
$metadata = Get-Content -LiteralPath (Join-Path $plugin 'plugin.json') -Raw | ConvertFrom-Json
if ($manifest.version -ne $metadata.version -or $manifest.name -ne $metadata.name) {
    throw 'Update the desktop manifest to match the plugin name and version.'
}

# Keep the bundle limited to runtime files, even in a working checkout.
$files = [ordered]@{
    'manifest.json' = Join-Path $PSScriptRoot 'manifest.json'
    'icon.png' = Join-Path $plugin 'assets/quixel.png'
    'bin/quixel-megascans-mcp.exe' = Join-Path $plugin 'bin/quixel-megascans-mcp.exe'
}
foreach ($path in $files.Values) {
    if (-not (Test-Path -LiteralPath $path -PathType Leaf)) { throw "Missing file $path" }
}
$dir = New-Item -Path $OutputDirectory -ItemType Directory -Force
$output = Join-Path $dir.FullName 'Quixel-Megascans-Desktop.mcpb'
$tempFile = Join-Path $dir.FullName ([IO.Path]::GetRandomFileName())
try {
    $archive = [IO.Compression.ZipFile]::Open($tempFile, 'Create')
    try {
        foreach ($entry in $files.GetEnumerator()) {
            [void][IO.Compression.ZipFileExtensions]::CreateEntryFromFile(
                $archive, $entry.Value, $entry.Key, [IO.Compression.CompressionLevel]::Optimal)
        }
    } finally {
        $archive.Dispose()
    }
    Move-Item -LiteralPath $tempFile -Destination $output -Force
    Get-FileHash -LiteralPath $output -Algorithm SHA256
} finally {
    if (Test-Path -LiteralPath $tempFile) { Remove-Item -LiteralPath $tempFile }
}

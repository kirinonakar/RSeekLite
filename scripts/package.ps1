param([string]$Version = "0.1.0")
$ErrorActionPreference = 'Stop'
Set-Location (Split-Path $PSScriptRoot -Parent)
cargo build --release --locked
if ($LASTEXITCODE) {throw "Cargo build failed"}
$dest = Join-Path $PWD 'dist'
New-Item -ItemType Directory -Path $dest -Force | Out-Null
$release = 'target/x86_64-pc-windows-msvc/release'
Copy-Item "$release/RSeekLite.exe", "$release/RSeekLite-cli.exe", THIRD-PARTY-NOTICES.txt $dest -Force
$compiler = Get-Command ISCC.exe -ErrorAction SilentlyContinue
$iscc = if ($compiler) {$compiler.Source} else {Join-Path ${env:ProgramFiles(x86)} 'Inno Setup 6/ISCC.exe'}
& $iscc "/DAppVersion=$Version" "/O$dest" installer/RSeekLite.iss
if ($LASTEXITCODE) {throw "Installer build failed"}
Get-FileHash "$dest/RSeekLite.exe", "$dest/RSeekLite-cli.exe", "$dest/RSeekLite-Setup-x64.exe" -Algorithm SHA256 | ForEach-Object {
    '{0}  {1}' -f $_.Hash.ToLowerInvariant(),(Split-Path $_.Path -Leaf)
} | Set-Content "$dest/SHA256SUMS.txt" -Encoding ascii


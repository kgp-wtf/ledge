# Builds the portable program and the installer into dist\.
# Needs Rust and Inno Setup 6 or later.
$ErrorActionPreference = 'Stop'
Set-Location $PSScriptRoot
$version = (Select-String -Path Cargo.toml -Pattern '^version = "(.+)"').Matches[0].Groups[1].Value

# Keeps this computer's folder names, and so the user name, out of the program.
$cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { "$env:USERPROFILE\.cargo" }
$env:RUSTFLAGS = "--remap-path-prefix=$cargoHome=cargo --remap-path-prefix=$PSScriptRoot=ledge"
cargo build --release
if ($LASTEXITCODE) { throw 'The build failed.' }

$target = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { 'target' }
New-Item -ItemType Directory -Force dist | Out-Null
Copy-Item "$target\release\ledge.exe" dist\ledge.exe
$bytes = [Text.Encoding]::GetEncoding(28591).GetString([IO.File]::ReadAllBytes("$PWD\dist\ledge.exe"))
if ($bytes -match [regex]::Escape($env:USERPROFILE.Substring(3)) -or $bytes -match [regex]::Escape($env:USERPROFILE.Substring(3).Replace('\', '/'))) {
    throw 'The program contains the path of your user folder.'
}

$iscc = (Get-Command iscc -ErrorAction SilentlyContinue).Source
if (-not $iscc) {
    $iscc = "$env:LOCALAPPDATA\Programs", ${env:ProgramFiles(x86)}, $env:ProgramFiles |
        ForEach-Object { "$_\Inno Setup 7\ISCC.exe", "$_\Inno Setup 6\ISCC.exe" } | Where-Object { Test-Path $_ } | Select-Object -First 1
}
if (-not $iscc) { throw 'Inno Setup was not found.' }
& $iscc /Q "/DVersion=$version" installer.iss
if ($LASTEXITCODE) { throw 'Making the installer failed.' }
Move-Item -Force dist\ledge.exe "dist\Ledge-$version-Portable.exe"
Get-ChildItem "dist\Ledge-$version-*.exe" | Get-FileHash | ForEach-Object { "$($_.Hash.ToLower())  $(Split-Path $_.Path -Leaf)" }

# Run from the repo root on a fresh Windows runner. Publication is a separate step.
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true
$bin = 'target/x86_64-pc-windows-msvc/release'
$stage = 'concierge-plugin-windows-x64'
$setup = 'Universal-Concierge-windows-setup.exe'
$programs = 'concierge-plugin.exe', 'concierge-kernel.exe', 'concierge-resident.exe'
New-Item -ItemType Directory -Path 'dist', "$stage/licenses/gui", "$stage/licenses/mcp" -Force | Out-Null
foreach ($name in $programs) { Copy-Item "$bin/$name" "$stage/" }
Get-ChildItem $bin -Filter '*.dll' | ForEach-Object {
    [IO.File]::Copy($_.FullName, (Join-Path (Resolve-Path $stage) $_.Name))
}
Copy-Item LICENSE, ATTRIBUTION.md, packaging/windows/launch.vbs "$stage/"
Copy-Item turbovec-main/turbovec/LICENSE "$stage/licenses/TURBOVEC-LICENSE.txt"
foreach ($crate in 'gui', 'mcp') {
    Copy-Item "crates/$crate/src/engines/*LICENSE*" "$stage/licenses/$crate/"
}
$magick = (Get-Command magick -ErrorAction SilentlyContinue).Source
if (!$magick) {
    choco install imagemagick -y --no-progress
    $magick = (Get-ChildItem 'C:\Program Files\ImageMagick*\magick.exe' | Select-Object -First 1).FullName
}
& $magick crates/gui/src/logo.png -background none -define 'icon:auto-resize=256,128,64,48,32,16' "$stage/icon.ico"
& 7z a -tzip "dist/$stage.zip" $stage | Out-Null
& 7z t "dist/$stage.zip" | Out-Null
Copy-Item packaging/windows/preview.iss "$stage/"
$iscc = 'C:\Program Files (x86)\Inno Setup 6\ISCC.exe'
if (!(Test-Path $iscc)) { choco install innosetup -y --no-progress }
& $iscc "$stage/preview.iss"
Move-Item "$stage/$setup" "dist/$setup"
$testRoot = Join-Path $env:RUNNER_TEMP 'concierge-check'
$installed = Join-Path $testRoot 'installed'
$env:CONCIERGE_WORKDIR = Join-Path $testRoot 'profile'
Expand-Archive "dist/$stage.zip" -DestinationPath $testRoot
$install = Start-Process -FilePath "dist/$setup" -Wait -PassThru -ArgumentList @('/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART', "/DIR=`"$installed`"")
if ($install.ExitCode -ne 0) { throw "Setup exited with $($install.ExitCode)" }
foreach ($name in $programs) {
    $portable = (Get-FileHash "$testRoot/$stage/$name").Hash
    if ($portable -ne (Get-FileHash "$installed/$name").Hash) { throw "Installed $name differs from zip" }
}
& "$testRoot/$stage/concierge-plugin.exe" --help
& "$installed/concierge-plugin.exe" init
if (!(Test-Path "$env:CONCIERGE_WORKDIR/.concierge/config.toml")) { throw 'Store initialization failed' }
# A deliberately unknown command should show usage without starting the kernel daemon.
$kernel = Start-Process "$installed/concierge-kernel.exe" -ArgumentList 'preview-probe' -Wait -PassThru -RedirectStandardError "$testRoot/kernel.txt"
if ($kernel.ExitCode -ne 2 -or !(Select-String -Path "$testRoot/kernel.txt" -SimpleMatch 'usage: concierge-kernel')) { throw 'Kernel startup failed' }
$resident = Start-Process "$installed/concierge-resident.exe" -ArgumentList "--name probe --workdir `"$env:CONCIERGE_WORKDIR`"" -PassThru
try {
    $heartbeat = "$env:CONCIERGE_WORKDIR/.concierge/residents/probe.json"
    for ($i = 0; $i -lt 30 -and !(Test-Path $heartbeat); $i++) { Start-Sleep -Seconds 1 }
    if ($resident.HasExited -or !(Test-Path $heartbeat)) { throw 'Resident heartbeat missing' }
} finally {
    if (!$resident.HasExited) { $resident.Kill(); $resident.WaitForExit() }
}
Get-ChildItem dist -File | Sort-Object Name | ForEach-Object {
    '{0}  {1}' -f (Get-FileHash $_.FullName -Algorithm SHA256).Hash.ToLowerInvariant(), $_.Name
} | Set-Content SHASUMS256.txt -Encoding ascii
Move-Item SHASUMS256.txt dist/

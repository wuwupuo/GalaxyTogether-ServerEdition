#requires -Version 7.2
# One-click build for the server edition.
#   .\Build-All.ps1              build client + Windows server
#   .\Build-All.ps1 -ClientOnly  build only the mod client
#   .\Build-All.ps1 -ServerOnly  build only galaxy-server (Rust only; no ONI needed)
param([switch]$ClientOnly,[switch]$ServerOnly)
$ErrorActionPreference = 'Stop'
if(!$ServerOnly){
    & "$PSScriptRoot/Build-Client.ps1"
    if($LASTEXITCODE -and $LASTEXITCODE -ne 0){ throw "Client build failed (exit $LASTEXITCODE)" }
}
if(!$ClientOnly){
    & "$PSScriptRoot/Build-Server.ps1"
    if($LASTEXITCODE -and $LASTEXITCODE -ne 0){ throw "Server build failed (exit $LASTEXITCODE)" }
}
Write-Host ''
Write-Host 'Client output: build\native-coop\GalaxyNativePreview\'
Write-Host 'Server output: rust\dist\galaxy-server.exe (Windows)'

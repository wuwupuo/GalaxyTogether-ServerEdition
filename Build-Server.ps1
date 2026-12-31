#requires -Version 7.2
# Builds the Rust relay server only. The mod client build is Coop/native/Build.ps1.
param([switch]$Docker)
$ErrorActionPreference = 'Stop'
$root = $PSScriptRoot
$rust = Join-Path $root 'rust'
$cargo = Get-Command cargo -ErrorAction SilentlyContinue
if(!$cargo -and (Test-Path -LiteralPath "$HOME/.cargo/bin/cargo.exe")){ $cargo = Get-Item -LiteralPath "$HOME/.cargo/bin/cargo.exe" }
if(!$cargo){ throw 'Rust cargo was not found. Install Rust stable first.' }
Push-Location -LiteralPath $rust
$oldTmp = $env:TMP; $oldTemp = $env:TEMP
$rustTmp = Join-Path $rust 'tmp'
[void][IO.Directory]::CreateDirectory($rustTmp)
$env:TMP = $rustTmp; $env:TEMP = $rustTmp
try {
    if($Docker){
        docker build -f deploy/Dockerfile -t galaxy-server .
        if($LASTEXITCODE){ throw 'docker build failed' }
        return
    }
    & $cargo.Source build --release -p galaxy-server
    if($LASTEXITCODE){ throw 'galaxy-server build failed' }
    $dist = Join-Path $rust 'dist'
    [void][IO.Directory]::CreateDirectory($dist)
    $exe = Join-Path $rust 'target/release/galaxy-server.exe'
    if(!(Test-Path -LiteralPath $exe)){ throw "Missing $exe" }
    Copy-Item -LiteralPath $exe -Destination $dist -Force
    Write-Host "Server binary: $rust/target/release/galaxy-server.exe"
    Write-Host "Example config: rust/deploy/server.example.json"
} finally { $env:TMP = $oldTmp; $env:TEMP = $oldTemp; Pop-Location }

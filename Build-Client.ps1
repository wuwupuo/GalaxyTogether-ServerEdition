#requires -Version 7.2
# Builds the Windows mod client (C# + Rust galaxy_client.dll) into:
#   build/native-coop/GalaxyNativePreview/
# Requires: Steam ONI build 766861 + Spaced Out, PowerShell 7.2+, Rust stable.
# The actual work is in Coop/native/Build.ps1 (kept upstream-compatible).
& "$PSScriptRoot/Coop/native/Build.ps1" @args

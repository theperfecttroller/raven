# Builds Raven. GPUI needs Rust 1.100+.
# If a project-local toolchain exists on D: (D:\.rustup / D:\.cargo), it's used
# so the system-wide Rust is left untouched; otherwise the normal one is used.
param([switch]$Release, [switch]$Run)
if (Test-Path 'D:\.rustup') { $env:RUSTUP_HOME = 'D:\.rustup' }
if (Test-Path 'D:\.cargo') { $env:CARGO_HOME = 'D:\.cargo' }
Set-Location $PSScriptRoot
$cargoArgs = @(if ($Run) { 'run' } else { 'build' })
if ($Release) { $cargoArgs += '--release' }
& rustup run stable cargo @cargoArgs

# The Windows VM's build tools (scripts/windows-vm.sh tools): Visual Studio's
# C++ Build Tools (MSVC, the Windows SDK, CMake) and Rust's stable
# toolchain through rustup, for the user SSH logs in as.
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$d = "$env:TEMP\setup"
New-Item -ItemType Directory -Force $d | Out-Null
if (-not (Get-ChildItem 'C:\Program Files (x86)\Microsoft Visual Studio\*\BuildTools\VC\Tools\MSVC' -ErrorAction SilentlyContinue)) {
    Write-Output 'build tools: installing'
    Invoke-WebRequest https://aka.ms/vs/17/release/vs_buildtools.exe -OutFile "$d\vs_buildtools.exe"
    $p = Start-Process "$d\vs_buildtools.exe" -Wait -PassThru -ArgumentList `
        '--quiet', '--wait', '--norestart', '--nocache', '--add', 'Microsoft.VisualStudio.Workload.VCTools', '--includeRecommended'
    if ($p.ExitCode -notin 0, 3010) { throw "build tools: exit $($p.ExitCode)" }
}
if (-not (Test-Path "$env:USERPROFILE\.cargo\bin\cargo.exe")) {
    Write-Output 'rust: installing'
    Invoke-WebRequest https://static.rust-lang.org/rustup/dist/x86_64-pc-windows-msvc/rustup-init.exe -OutFile "$d\rustup-init.exe"
    # Through cmd: rustup's progress on stderr isn't an error.
    cmd /c "$d\rustup-init.exe -y --default-toolchain stable --profile minimal -c clippy -c rustfmt 2>&1" | Select-Object -Last 1
}
cmd /c "%USERPROFILE%\.cargo\bin\rustup.exe update stable 2>&1" | Select-Object -Last 1
& "$env:USERPROFILE\.cargo\bin\cargo.exe" --version

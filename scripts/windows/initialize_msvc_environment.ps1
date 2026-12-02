function Initialize-MsvcEnvironment {
    if (-not $IsWindows -and $env:OS -ne "Windows_NT") {
        return
    }

    $vsWhereCandidates = @()
    if (-not [string]::IsNullOrWhiteSpace(${env:ProgramFiles(x86)})) {
        $vsWhereCandidates += Join-Path ${env:ProgramFiles(x86)} "Microsoft Visual Studio\Installer\vswhere.exe"
    }
    if (-not [string]::IsNullOrWhiteSpace($env:ProgramFiles)) {
        $vsWhereCandidates += Join-Path $env:ProgramFiles "Microsoft Visual Studio\Installer\vswhere.exe"
    }

    $vsWhere = $vsWhereCandidates |
        Where-Object { Test-Path -LiteralPath $_ } |
        Select-Object -First 1
    if ([string]::IsNullOrWhiteSpace($vsWhere)) {
        throw "Visual Studio Installer's vswhere.exe was not found. Install Visual Studio Build Tools with the 'Desktop development with C++' workload and a Windows SDK."
    }

    $installPath = & $vsWhere -latest -products "*" -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
    if ($LASTEXITCODE -ne 0 -or [string]::IsNullOrWhiteSpace(($installPath | Select-Object -First 1))) {
        throw "No Visual Studio installation with the x64 C++ build tools was found. Install the 'Desktop development with C++' workload and a Windows SDK."
    }

    $vsDevCmd = Join-Path ($installPath | Select-Object -First 1) "Common7\Tools\VsDevCmd.bat"
    if (-not (Test-Path -LiteralPath $vsDevCmd)) {
        throw "Visual Studio developer environment script not found: $vsDevCmd"
    }

    $command = 'call "' + $vsDevCmd + '" -no_logo -arch=x64 -host_arch=x64 >nul && set'
    $environmentLines = & $env:ComSpec /d /s /c $command
    if ($LASTEXITCODE -ne 0) {
        throw "VsDevCmd failed to initialize the x64 MSVC environment (exit code $LASTEXITCODE)."
    }

    foreach ($line in $environmentLines) {
        $separator = $line.IndexOf("=")
        if ($separator -gt 0) {
            $name = $line.Substring(0, $separator)
            $value = $line.Substring($separator + 1)
            [Environment]::SetEnvironmentVariable($name, $value, "Process")
        }
    }

    if ([string]::IsNullOrWhiteSpace($env:INCLUDE) -or [string]::IsNullOrWhiteSpace($env:LIB)) {
        throw "VsDevCmd completed without setting INCLUDE and LIB; repair the Visual Studio C++ Build Tools installation."
    }

    Write-Host "Initialized x64 MSVC build environment from $installPath"
}

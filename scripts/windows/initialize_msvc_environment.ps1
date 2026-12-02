function Initialize-MsvcEnvironment {
    if ($env:OS -ne "Windows_NT") {
        return
    }

    $vsWhereCandidates = @()
    $vsWhereCommand = Get-Command vswhere.exe -ErrorAction SilentlyContinue
    if ($null -ne $vsWhereCommand) {
        $vsWhereCandidates += $vsWhereCommand.Source
    }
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

    $explicitInstallPath = $env:ASI_VS_INSTALLATION_PATH
    if (-not [string]::IsNullOrWhiteSpace($explicitInstallPath)) {
        $installPaths = @((Resolve-Path -LiteralPath $explicitInstallPath -ErrorAction Stop).Path)
    } else {
        $installPathOutput = & $vsWhere -all -products "*" -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
        if ($LASTEXITCODE -ne 0) {
            throw "vswhere failed to locate Visual Studio (exit code $LASTEXITCODE)."
        }
        $installPaths = @($installPathOutput | Where-Object { -not [string]::IsNullOrWhiteSpace($_) })
    }

    $toolsets = @(
        foreach ($candidateInstall in $installPaths) {
            $msvcRoot = Join-Path $candidateInstall "VC\Tools\MSVC"
            if (Test-Path -LiteralPath $msvcRoot) {
                foreach ($toolset in (Get-ChildItem -LiteralPath $msvcRoot -Directory -ErrorAction SilentlyContinue)) {
                    $includePath = Join-Path $toolset.FullName "include"
                    $headerPath = Join-Path $includePath "vcruntime.h"
                    if (Test-Path -LiteralPath $headerPath) {
                        [PSCustomObject]@{
                            InstallPath = $candidateInstall
                            ToolsetPath = $toolset.FullName
                            IncludePath = $includePath
                            Version = $toolset.Name
                        }
                    }
                }
            }
        }
    )
    $selectedToolset = $toolsets |
        Sort-Object { [version]$_.Version } -Descending |
        Select-Object -First 1
    if ($null -eq $selectedToolset) {
        $searchedPaths = @(
            foreach ($candidateInstall in $installPaths) {
                Join-Path $candidateInstall "VC\Tools\MSVC"
            }
        ) -join "; "
        throw "The MSVC C++ headers are not installed (vcruntime.h was not found). Checked: $searchedPaths. In Visual Studio Installer, modify the selected installation and install 'MSVC v143 - VS 2022 C++ x64/x86 build tools' plus a Windows SDK."
    }

    $installPath = $selectedToolset.InstallPath
    $msvcIncludePath = $selectedToolset.IncludePath

    $vsDevCmd = Join-Path $installPath "Common7\Tools\VsDevCmd.bat"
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

    $includeEntries = @($env:INCLUDE -split ';' | Where-Object { -not [string]::IsNullOrWhiteSpace($_) })
    if (-not ($includeEntries | Where-Object { $_.TrimEnd('\') -ieq $msvcIncludePath.TrimEnd('\') })) {
        $env:INCLUDE = (@($msvcIncludePath) + $includeEntries) -join ';'
    }
    if (-not (Test-Path -LiteralPath (Join-Path $msvcIncludePath 'vcruntime.h'))) {
        throw "The MSVC C++ headers are missing from $msvcIncludePath. In Visual Studio Installer, modify this installation and install 'MSVC v143 - VS 2022 C++ x64/x86 build tools' plus a Windows SDK."
    }

    Write-Host "Initialized x64 MSVC build environment from $installPath (toolset $($selectedToolset.Version))"
}

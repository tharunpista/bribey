# Installs the prebuilt `bribey` binary on Windows (PowerShell 5.1 or 7).
#   irm https://raw.githubusercontent.com/tharunpista/bribey/main/install.ps1 | iex
# $env:BRIBEY_BASE_URL = url   download from here instead of the latest GitHub release (for testing)

# A function, and `throw` rather than `exit`, so `irm | iex` never closes the user's shell.
function Install-Bribey {
    $ErrorActionPreference = 'Stop'
    $ProgressPreference = 'SilentlyContinue'  # the 5.1 progress bar makes downloads very slow
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
    $repo = 'https://github.com/tharunpista/bribey'
    $base = if ($env:BRIBEY_BASE_URL) { $env:BRIBEY_BASE_URL } else { "$repo/releases/latest/download" }
    function Step($text) { Write-Host "==> $text" }

    $arch = $env:PROCESSOR_ARCHITECTURE
    if ($env:PROCESSOR_ARCHITEW6432) { $arch = $env:PROCESSOR_ARCHITEW6432 }
    # ARM64 Windows runs the x64 build under emulation.
    if ($arch -ne 'AMD64' -and $arch -ne 'ARM64') { throw "unsupported architecture: $arch" }
    $asset = 'bribey-x86_64-pc-windows-msvc.zip'

    $tmp = Join-Path ([IO.Path]::GetTempPath()) ([IO.Path]::GetRandomFileName())
    New-Item -ItemType Directory -Path $tmp | Out-Null
    try {
        Step "Downloading $asset"
        foreach ($file in $asset, 'SHA256SUMS') {
            try { Invoke-WebRequest -UseBasicParsing -Uri "$base/$file" -OutFile "$tmp\$file" }
            catch { throw "could not download $base/$file : $_" }
        }

        Step 'Verifying the checksum'
        $want = $null
        foreach ($line in Get-Content "$tmp\SHA256SUMS") {
            $hash, $name = $line -split '\s+', 2
            if ($name -and $name.TrimStart('*').Trim() -eq $asset) { $want = $hash }
        }
        if (-not $want) { throw "SHA256SUMS has no entry for $asset" }
        if ((Get-FileHash -Algorithm SHA256 "$tmp\$asset").Hash -ne $want) {
            throw "checksum mismatch for $asset; nothing was installed"
        }

        $dir = "$env:LOCALAPPDATA\bribey\bin"
        Step "Installing to $dir"
        Expand-Archive -Path "$tmp\$asset" -DestinationPath "$tmp\out" -Force
        # Run the new binary before it replaces a working one.
        $version = & "$tmp\out\bribey.exe" --version
        if ($LASTEXITCODE -ne 0) { throw 'the downloaded binary does not run on this system' }
        New-Item -ItemType Directory -Path $dir -Force | Out-Null
        try { Move-Item -Force "$tmp\out\bribey.exe" "$dir\bribey.exe" }
        catch { throw "cannot replace $dir\bribey.exe (close any running bribey and try again): $_" }
        Write-Host $version
    } finally {
        Remove-Item -Recurse -Force $tmp -ErrorAction SilentlyContinue
    }

    # Read the user PATH unexpanded so entries such as %USERPROFILE%\x survive the rewrite.
    $key = Get-Item 'HKCU:\Environment'
    $userPath = [string]$key.GetValue('Path', '', 'DoNotExpandEnvironmentNames')
    if (($userPath -split ';') -notcontains $dir) {
        $new = (@($userPath.TrimEnd(';'), $dir) | Where-Object { $_ }) -join ';'
        Set-ItemProperty -Path 'HKCU:\Environment' -Name Path -Value $new -Type ExpandString
        # Setting and clearing any variable tells running programs the environment changed.
        [Environment]::SetEnvironmentVariable('BRIBEY_PATH_REFRESH', '1', 'User')
        [Environment]::SetEnvironmentVariable('BRIBEY_PATH_REFRESH', $null, 'User')
        Step "Added $dir to your user PATH"
    }
    if (($env:Path -split ';') -notcontains $dir) { $env:Path = "$env:Path;$dir" }

    Step 'Done. Next steps'
    Write-Host '1. Run:        bribey'
    Write-Host '2. Set up:     bribey setup'
    Write-Host '3. Add a key:  bribey key set NAME'
    Write-Host "4. Docs:       $repo#readme"
    Write-Host "5. Uninstall:  Remove-Item '$dir\bribey.exe'   (settings stay in %APPDATA%\bribey)"
}

Install-Bribey

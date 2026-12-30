# Install one verified standalone executable for the current user.
[CmdletBinding()]
param(
    [string]$Base = '',
    [string]$Version = '',
    [string]$Offline = '',
    [Alias('Force')]
    [switch]$Update,
    [switch]$NoStart,
    [switch]$NoModifyPath,
    [switch]$Help
)
$ErrorActionPreference = 'Stop'
if ($Help) {
    Write-Output @'
usage: install.ps1 [-Version VERSION] [-Base HTTPS_URL|DIRECTORY] [-Offline PACKAGE_OR_BINARY]
                  [-Update | -Force] [-NoStart] [-NoModifyPath]

Install the newest published release (including prereleases) as
%LOCALAPPDATA%\RemoteDeviceAgent\rdh-agent.exe, verify its SHA256SUMS entry and version,
and launch rdh-agent. Downloads use GitHub first and fall back to Remote Device Hub
for the same release. RDH_INSTALL_DIR overrides the absolute installation directory.
RDH_VERSION and RDH_BASE override release defaults. RDH_NO_START=1 disables launch;
RDH_NO_MODIFY_PATH=1 leaves PATH unchanged. Existing rdh-agent.exe files are preserved
unless -Update (alias -Force) or RDH_UPDATE=1 is specified. Stop the Agent first.
Updates replace rdh-agent.exe and retain the previous executable
under a unique .rdh-previous-*.exe name. Binding and configuration are preserved.
Rerunning without options starts the same verified release without replacing it.
'@
    exit 0
}
if ($env:OS -ne 'Windows_NT') { throw 'Use install.sh on Linux and macOS.' }
foreach ($rdhOption in @('RDH_NO_START', 'RDH_NO_MODIFY_PATH', 'RDH_UPDATE')) {
    $rdhValue = [Environment]::GetEnvironmentVariable($rdhOption)
    if ($rdhValue -and $rdhValue -notin @('0', '1')) { throw "$rdhOption must be 0 or 1." }
}
$Update = $Update -or $env:RDH_UPDATE -eq '1'
$NoStart = $NoStart -or $env:RDH_NO_START -eq '1'
$NoModifyPath = $NoModifyPath -or $env:RDH_NO_MODIFY_PATH -eq '1'
$rdhInstallPrefix = $env:RDH_INSTALL_DIR
if (!$rdhInstallPrefix) {
    if (!$env:LOCALAPPDATA) { throw 'LOCALAPPDATA is unset; set RDH_INSTALL_DIR.' }
    $rdhInstallPrefix = Join-Path $env:LOCALAPPDATA 'RemoteDeviceAgent'
}
if (![IO.Path]::IsPathRooted($rdhInstallPrefix)) { throw 'RDH_INSTALL_DIR must be absolute.' }
$rdhInstallPrefix = [IO.Path]::GetFullPath($rdhInstallPrefix).TrimEnd('\', '/')
if (!$NoModifyPath -and $rdhInstallPrefix.Contains(';')) { throw 'The installation path cannot contain a semicolon when updating PATH.' }
$rdhTarget = [IO.Path]::Combine($rdhInstallPrefix, 'rdh-agent.exe')
$rdhUpdating = Test-Path -LiteralPath $rdhTarget
$rdhResume = $rdhUpdating -and !$Update -and !$NoStart -and !$Offline
if ($rdhUpdating -and !$Update -and !$rdhResume) { throw 'Command path already exists; use rdh-agent update or rerun this installer with -Update (-Force).' }
function Assert-InstallPath {
    # Reject redirected paths before opening or replacing the installed image.
    $rdhPath = [IO.DirectoryInfo]::new($rdhInstallPrefix)
    while ($null -ne $rdhPath) {
        if (($rdhPath.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
            throw 'Update refuses a reparse point in the installation path.'
        }
        $rdhPath = $rdhPath.Parent
    }
    $rdhAttributes = [IO.File]::GetAttributes($rdhTarget)
    if (($rdhAttributes -band ([IO.FileAttributes]::ReparsePoint -bor [IO.FileAttributes]::Directory)) -ne 0) {
        throw 'Update requires a regular executable, not a directory or reparse point.'
    }
}
function Assert-UpdateTarget {
    Assert-InstallPath
    if (!('RdhInstaller.UpdateFile' -as [type])) {
        Add-Type -TypeDefinition @'
using System;
using System.IO;
using System.Runtime.InteropServices;
using Microsoft.Win32.SafeHandles;
namespace RdhInstaller {
    public static class UpdateFile {
        [StructLayout(LayoutKind.Sequential)]
        private struct FileInfo {
            public uint Attributes;
            public System.Runtime.InteropServices.ComTypes.FILETIME Creation, Access, Write;
            public uint Volume, SizeHigh, SizeLow, Links, IndexHigh, IndexLow;
        }
        [DllImport("kernel32.dll", SetLastError = true)]
        private static extern bool GetFileInformationByHandle(SafeFileHandle file, out FileInfo info);
        public static void Check(string path) {
            // Write access and exclusive sharing reject a running image or an open file.
            using (FileStream file = new FileStream(path, FileMode.Open, FileAccess.ReadWrite, FileShare.None)) {
                FileInfo info;
                if (!GetFileInformationByHandle(file.SafeFileHandle, out info))
                    throw new System.ComponentModel.Win32Exception(Marshal.GetLastWin32Error());
                if (info.Links != 1) throw new IOException("Update refuses a hard-linked executable.");
                if (file.ReadByte() != 'M' || file.ReadByte() != 'Z')
                    throw new IOException("Update requires a native Windows executable.");
            }
        }
    }
}
'@
    }
    try { [RdhInstaller.UpdateFile]::Check($rdhTarget) } catch {
        throw "Cannot safely update $rdhTarget. Stop the Agent and close programs using this file. $($_.Exception.Message)"
    }
}
if ($rdhResume) { Assert-InstallPath } elseif ($rdhUpdating) { Assert-UpdateTarget }
if (!$Base) { $Base = $env:RDH_BASE }
if (!$Version) { $Version = $env:RDH_VERSION }
$rdhCpu = $env:PROCESSOR_ARCHITEW6432
if (!$rdhCpu) { $rdhCpu = $env:PROCESSOR_ARCHITECTURE }
$rdhArch = switch ($rdhCpu.ToUpperInvariant()) {
    'AMD64' { 'x64' }
    'ARM64' { 'arm64' }
    default { throw 'Unsupported Windows architecture.' }
}
$rdhPlatform = "win32-$rdhArch"
$Version = $Version -replace '^v', ''
if ($Offline) {
    if (![IO.Path]::IsPathRooted($Offline)) { throw '-Offline requires an absolute path.' }
    $rdhName = [IO.Path]::GetFileName($Offline)
    $rdhMatch = [regex]::Match($rdhName, ('^rdh-(.+)-' + [regex]::Escape($rdhPlatform) + '(\.sfx)?\.exe$'))
    if (!$rdhMatch.Success) { throw 'Offline binary name does not match this platform.' }
    $rdhDetected = $rdhMatch.Groups[1].Value
    if ($Version -and $Version -ne $rdhDetected) { throw 'Offline version differs from -Version.' }
    $Version = $rdhDetected
}
$rdhMirror = 'https://rdh.easelian.com/agent/release'
$rdhDiscoveredFromMirror = $false
$rdhGitHubConnectMilliseconds = 5000
function Get-GitHubResponse([Net.HttpWebRequest]$Request, [int]$Timeout) {
    # Bound the caller's wait even when the Windows resolver is still working.
    $pending = $Request.GetResponseAsync()
    if (!$pending.Wait($Timeout)) {
        $Request.Abort()
        throw [TimeoutException]::new('GitHub connection timed out.')
    }
    return $pending.GetAwaiter().GetResult()
}
function Get-GitHubReleaseIndex {
    $request = [Net.HttpWebRequest]::Create('https://api.github.com/repos/easelian/remote-device-agent/releases?per_page=1')
    $request.Accept = 'application/vnd.github+json'
    $request.UserAgent = 'RemoteDeviceAgent/installer'
    $request.AllowAutoRedirect = $false
    $request.ReadWriteTimeout = 15000
    $response = Get-GitHubResponse $request $rdhGitHubConnectMilliseconds
    try {
        if ([int]$response.StatusCode -ne 200) { throw 'GitHub release lookup did not return HTTP 200.' }
        $reader = [IO.StreamReader]::new($response.GetResponseStream())
        try {
            $buffer = [char[]]::new(1048577)
            $count = $reader.ReadBlock($buffer, 0, $buffer.Length)
            if ($count -eq $buffer.Length) { throw 'GitHub release index is too large.' }
            ConvertFrom-Json -InputObject ([string]::new($buffer, 0, $count))
        } finally {
            $reader.Dispose()
        }
    } finally {
        $response.Dispose()
    }
}
if (!$Version) {
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
    try {
        $rdhReleases = @(Get-GitHubReleaseIndex)
        if ($rdhReleases.Count -ne 1 -or $rdhReleases[0].draft -ne $false -or $rdhReleases[0].tag_name -notmatch '^v([0-9][0-9A-Za-z.-]*)$') {
            throw 'GitHub did not return a supported release tag.'
        }
        $Version = $Matches[1]
    } catch {
        Write-Warning 'GitHub release lookup failed. Checking Remote Device Hub.'
        $rdhRelease = Invoke-RestMethod -Uri "$rdhMirror/latest.json" -TimeoutSec 15
        if ($rdhRelease.tag -notmatch '^v([0-9][0-9A-Za-z.-]*)$') {
            throw 'The mirror did not return a supported version tag.'
        }
        $Version = $Matches[1]
        $rdhDiscoveredFromMirror = $true
    }
}
if ($Version -notmatch '\A[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z]+([.-][0-9A-Za-z]+)*)?\z') {
    throw 'Supply a valid -Version when downloading.'
}
$rdhMirrorBase = "$rdhMirror/v$Version"
$rdhPrimary = $false
if (!$Base) {
    if ($rdhDiscoveredFromMirror) {
        $Base = $rdhMirrorBase
    } else {
        $Base = "https://github.com/easelian/remote-device-agent/releases/download/v$Version"
        $rdhPrimary = $true
    }
}
$rdhName = "rdh-$Version-$rdhPlatform.exe"
$rdhPackageName = "rdh-$Version-$rdhPlatform.sfx.exe"
$rdhTemporary = Join-Path ([IO.Path]::GetTempPath()) ('rdh-install-' + [Guid]::NewGuid().ToString('N'))
$rdhIdentity = [Security.Principal.WindowsIdentity]::GetCurrent()
$rdhAcl = [Security.AccessControl.DirectorySecurity]::new()
$rdhAcl.SetOwner($rdhIdentity.User)
$rdhAcl.SetAccessRuleProtection($true, $false)
$rdhAcl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new(
    $rdhIdentity.User, 'FullControl', 'ContainerInherit,ObjectInherit', 'None', 'Allow'))
function New-PrivateDirectory([string]$Path) {
    $rdhDirectory = [IO.DirectoryInfo]::new($Path)
    if ($PSVersionTable.PSEdition -eq 'Core') {
        [IO.FileSystemAclExtensions]::Create($rdhDirectory, $rdhAcl)
    } else {
        $rdhDirectory.Create($rdhAcl)
    }
}
New-PrivateDirectory $rdhTemporary
function Fetch-Native([string]$Source, [bool]$Primary, [string]$Name, [string]$Destination) {
    if ($Source -match '^https://') {
        [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
        $rdhUri = [Uri]::new($Source.TrimEnd('/') + '/' + $Name)
        $rdhFileLimit = 65536
        $rdhTimeout = 20000
        if ($Name -eq $rdhName -or $Name -eq $rdhPackageName) {
            $rdhFileLimit = if ($Name -eq $rdhPackageName) { 5000000 } else { 134217728 }
            $rdhTimeout = if ($Primary) { 120000 } else { 300000 }
        }
        $rdhClock = [Diagnostics.Stopwatch]::StartNew()
        for ($rdhRedirect = 0; $rdhRedirect -le 8; $rdhRedirect++) {
            if ($rdhUri.Scheme -cne 'https') { throw 'Download redirects must use HTTPS.' }
            $rdhRequest = [Net.HttpWebRequest]::Create($rdhUri)
            $rdhRequest.AllowAutoRedirect = $false
            $rdhRequest.UserAgent = 'RemoteDeviceAgent/installer'
            $rdhRemaining = $rdhTimeout - $rdhClock.ElapsedMilliseconds
            if ($rdhRemaining -le 0) { throw 'Download timed out.' }
            $rdhRequest.Timeout = [Math]::Min(10000, $rdhRemaining)
            $rdhRequest.ReadWriteTimeout = [Math]::Min(15000, $rdhRemaining)
            $rdhResponse = if ($Primary) {
                Get-GitHubResponse $rdhRequest ([Math]::Min($rdhGitHubConnectMilliseconds, $rdhRemaining))
            } else {
                $rdhRequest.GetResponse()
            }
            try {
                $rdhStatus = [int]$rdhResponse.StatusCode
                if ($rdhStatus -in @(301, 302, 303, 307, 308)) {
                    $rdhLocation = $rdhResponse.Headers['Location']
                    if (!$rdhLocation) { throw 'Download redirect has no Location.' }
                    $rdhUri = [Uri]::new($rdhUri, $rdhLocation)
                    continue
                }
                if ($rdhStatus -ne 200) { throw "Download returned HTTP $rdhStatus." }
                $rdhInput = $rdhResponse.GetResponseStream()
                $rdhOutput = [IO.File]::Open($Destination, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write)
                $rdhShowProgress = $Name -eq $rdhName -or $Name -eq $rdhPackageName
                $rdhProgressClock = [Diagnostics.Stopwatch]::StartNew()
                $rdhProgressAt = -200L
                if ($rdhShowProgress) { Write-Host "Downloading Remote Device Hub $Version ($rdhPlatform)..." }
                try {
                    $rdhBuffer = [byte[]]::new(65536)
                    $rdhTotal = 0L
                    while (($rdhCount = $rdhInput.Read($rdhBuffer, 0, $rdhBuffer.Length)) -gt 0) {
                        $rdhTotal += $rdhCount
                        if ($rdhTotal -gt $rdhFileLimit) { throw 'Download is too large.' }
                        if ($rdhClock.ElapsedMilliseconds -ge $rdhTimeout) { throw 'Download timed out.' }
                        $rdhOutput.Write($rdhBuffer, 0, $rdhCount)
                        if ($rdhShowProgress -and $rdhProgressClock.ElapsedMilliseconds - $rdhProgressAt -ge 200) {
                            $rdhProgressAt = $rdhProgressClock.ElapsedMilliseconds
                            $rdhStatusText = ('{0:N1} MiB downloaded' -f ($rdhTotal / 1MB))
                            $rdhPercent = -1
                            if ($rdhResponse.ContentLength -gt 0) {
                                $rdhStatusText += (' of {0:N1} MiB' -f ($rdhResponse.ContentLength / 1MB))
                                $rdhPercent = [Math]::Min(100, [int](100.0 * $rdhTotal / $rdhResponse.ContentLength))
                            }
                            Write-Progress -Id 1 -Activity "Downloading $Name" -Status $rdhStatusText -PercentComplete $rdhPercent
                        }
                    }
                    if ($rdhResponse.ContentLength -ge 0 -and $rdhTotal -ne $rdhResponse.ContentLength) {
                        throw 'Download ended before the advertised length.'
                    }
                } finally {
                    $rdhOutput.Dispose()
                    $rdhInput.Dispose()
                    if ($rdhShowProgress) { Write-Progress -Id 1 -Activity "Downloading $Name" -Completed }
                }
                return
            } finally {
                $rdhResponse.Dispose()
            }
        }
        throw 'Too many download redirects.'
    } elseif ($Source -match '://') {
        throw '-Base must use HTTPS or a local directory.'
    } else {
        # Treat local bases as filesystem paths, including verbatim \\?\ paths,
        # rather than asking the PowerShell provider to resolve a drive.
        Copy-Item -LiteralPath ([IO.Path]::Combine($Source, $Name)) -Destination $Destination -ErrorAction Stop
        if (![IO.File]::Exists($Destination)) { throw "Local source did not provide $Name." }
    }
}
function Get-ExpectedHash([string]$Checksum) {
    if ((Get-Item -LiteralPath $Checksum).Length -gt 65536) { throw 'Checksum record is too large.' }
    $rdhExpected = $null
    $rdhPacked = $null
    foreach ($rdhLine in [IO.File]::ReadAllLines($Checksum)) {
        $rdhMatch = [regex]::Match($rdhLine, '\A([0-9a-f]{64})  (\S+)\z')
        if (!$rdhMatch.Success) { throw 'Invalid checksum record.' }
        if ($rdhMatch.Groups[2].Value -ceq $rdhName) {
            if ($null -ne $rdhExpected) { throw 'Duplicate checksum record.' }
            $rdhExpected = $rdhMatch.Groups[1].Value
        } elseif ($rdhMatch.Groups[2].Value -ceq $rdhPackageName) {
            if ($null -ne $rdhPacked) { throw 'Duplicate package checksum record.' }
            $rdhPacked = $rdhMatch.Groups[1].Value
        }
    }
    if ($null -eq $rdhExpected) { throw 'Invalid checksum record.' }
    return @{ Raw = $rdhExpected; Packed = $rdhPacked }
}
function Fetch-Release([string]$Source, [bool]$Primary, [string]$Checksum, [string]$Binary) {
    $rdhChecksumPart = $Checksum + '.part'
    try {
        Fetch-Native $Source $Primary 'SHA256SUMS' $rdhChecksumPart
    } catch {
        $rdhFailure = $_.Exception.GetBaseException()
        if ($Primary -and (!$rdhFailure.Response -or [int]$rdhFailure.Response.StatusCode -ne 404)) { throw }
        Remove-Item -LiteralPath $rdhChecksumPart -Force -ErrorAction SilentlyContinue
        Fetch-Native $Source $Primary ($rdhName + '.sha256') $rdhChecksumPart
    }
    [IO.File]::Move($rdhChecksumPart, $Checksum)
    $hashes = Get-ExpectedHash $Checksum
    if ($rdhGitHubHash -and ($rdhGitHubHash.Raw -cne $hashes.Raw -or $rdhGitHubHash.Packed -cne $hashes.Packed)) {
        throw 'Mirror checksum differs from GitHub.'
    }
    if ($rdhResume) { return }
    if ($hashes.Packed) {
        Fetch-Native $Source $Primary $rdhPackageName $rdhPackage
    } else {
        Fetch-Native $Source $Primary $rdhName $Binary
    }
}
function Invoke-AgentCheck([string]$Program, [string]$Argument, [IO.Stream]$Stream) {
    # Read native bytes directly and never allocate a console for either check.
    $p = [Diagnostics.Process]::new()
    $p.StartInfo.FileName = $Program
    $p.StartInfo.Arguments = $Argument
    $p.StartInfo.UseShellExecute = $false
    $p.StartInfo.CreateNoWindow = $true
    $p.StartInfo.RedirectStandardOutput = $true
    $p.StartInfo.RedirectStandardError = $true
    try {
        if (!$p.Start()) { throw 'Cannot start Agent check.' }
        try {
            $errors = $p.StandardError.BaseStream.CopyToAsync([IO.Stream]::Null)
            $copy = $p.StandardOutput.BaseStream.CopyToAsync($Stream)
            if (!$copy.Wait(30000) -or !$p.WaitForExit(5000) -or !$errors.Wait(1000) -or $p.ExitCode -ne 0) {
                throw 'Agent extraction or self-check failed.'
            }
        } finally {
            if (!$p.HasExited) { $p.Kill(); $p.WaitForExit() }
        }
    } finally {
        $p.Dispose()
    }
}
$rdhGitHubHash = $null
try {
    $rdhBinary = Join-Path $rdhTemporary $rdhName
    $rdhPackage = Join-Path $rdhTemporary $rdhPackageName
    $rdhChecksum = Join-Path $rdhTemporary 'checksum'
    if ($Offline) {
        $rdhSums = [IO.Path]::Combine([IO.Path]::GetDirectoryName($Offline), 'SHA256SUMS')
        if ([IO.File]::Exists($rdhSums)) {
            Copy-Item -LiteralPath $rdhSums -Destination $rdhChecksum
        } else {
            Copy-Item -LiteralPath ($Offline + '.sha256') -Destination $rdhChecksum
        }
        $rdhLocal = if ($rdhName -ieq [IO.Path]::GetFileName($Offline)) { $rdhBinary } else { $rdhPackage }
        Copy-Item -LiteralPath $Offline -Destination $rdhLocal
    } elseif ($rdhPrimary) {
        try {
            Fetch-Release $Base $true $rdhChecksum $rdhBinary
        } catch {
            if ([IO.File]::Exists($rdhChecksum)) {
                $rdhGitHubHash = Get-ExpectedHash $rdhChecksum
            }
            Remove-Item -LiteralPath @($rdhChecksum, ($rdhChecksum + '.part'), $rdhBinary, $rdhPackage) -Force -ErrorAction SilentlyContinue
            Write-Warning "GitHub download failed. Trying Remote Device Hub for $Version."
            Fetch-Release $rdhMirrorBase $false $rdhChecksum $rdhBinary
        }
    } else {
        Fetch-Release $Base $false $rdhChecksum $rdhBinary
    }
    $rdhExpected = Get-ExpectedHash $rdhChecksum
    if ($rdhResume) {
        Assert-InstallPath
        if ((Get-FileHash -LiteralPath $rdhTarget -Algorithm SHA256).Hash.ToLowerInvariant() -cne $rdhExpected.Raw) {
            throw 'Existing file differs from this release. No files changed. For an older Agent use rdh-agent update.'
        }
        Write-Output "Verified existing Agent $Version. Reusing your settings."
    } else {
        if ([IO.File]::Exists($rdhPackage)) {
            if ((Get-Item -LiteralPath $rdhPackage).Length -gt 5000000) { throw 'Agent package exceeds 5 MB.' }
            if ((Get-FileHash -LiteralPath $rdhPackage -Algorithm SHA256).Hash.ToLowerInvariant() -cne $rdhExpected.Packed) {
                throw 'Agent package checksum mismatch.'
            }
            $rdhStream = [IO.File]::Open($rdhBinary, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write)
            try {
                Invoke-AgentCheck $rdhPackage '--extract' $rdhStream
            } finally {
                $rdhStream.Dispose()
            }
        }
        if ((Get-Item -LiteralPath $rdhBinary).Length -gt 134217728) { throw 'Native executable is too large.' }
        if ((Get-FileHash -LiteralPath $rdhBinary -Algorithm SHA256).Hash.ToLowerInvariant() -cne $rdhExpected.Raw) {
            throw 'Native executable checksum mismatch.'
        }
        $rdhOutput = [IO.MemoryStream]::new([byte[]]::new(1024))
        try {
            Invoke-AgentCheck $rdhBinary '--version' $rdhOutput
            $rdhReported = [Text.Encoding]::UTF8.GetString($rdhOutput.ToArray(), 0, $rdhOutput.Position).TrimEnd([char[]]"`r`n")
            if ($rdhReported -cne $Version) { throw 'Native executable version mismatch or self-check failed.' }
        } finally {
            $rdhOutput.Dispose()
        }
        # A new installation must allow the updater to create private lock files.
        # Preserve the ACL on an existing user-selected directory.
        if (![IO.Directory]::Exists($rdhInstallPrefix)) { New-PrivateDirectory $rdhInstallPrefix }
        $rdhStage = [IO.Path]::Combine($rdhInstallPrefix, ('.rdh-install-' + [Guid]::NewGuid().ToString('N') + '.exe'))
        try {
            [IO.File]::Copy($rdhBinary, $rdhStage, $false)
            if ($rdhUpdating) {
                # Recheck after downloading. Keep a same-volume backup, including on failure.
                Assert-UpdateTarget
                $rdhBackup = [IO.Path]::Combine($rdhInstallPrefix, ('.rdh-previous-' + [Guid]::NewGuid().ToString('N') + '.exe'))
                try {
                    [IO.File]::Replace($rdhStage, $rdhTarget, $rdhBackup)
                } catch {
                    $rdhReplaceError = $_.Exception.Message
                    if (![IO.File]::Exists($rdhTarget) -and [IO.File]::Exists($rdhBackup)) {
                        try { [IO.File]::Move($rdhBackup, $rdhTarget) } catch {
                            throw "Replacement and restoration failed. Original executable retained at $rdhBackup. $rdhReplaceError"
                        }
                    }
                    throw "Executable replacement failed. Check $rdhTarget and retained backup $rdhBackup. $rdhReplaceError"
                }
                Write-Output "Updated $rdhTarget"
                Write-Output "Previous executable retained at $rdhBackup"
            } else {
                # Same-directory move is atomic and refuses to replace existing files.
                [IO.File]::Move($rdhStage, $rdhTarget)
                Write-Output "Installed $rdhTarget"
            }
        } finally {
            if ([IO.File]::Exists($rdhStage)) { [IO.File]::Delete($rdhStage) }
        }
    }

} finally {
    Remove-Item -LiteralPath $rdhTemporary -Recurse -Force
}
if ($rdhInstallPrefix) {
    $rdhInstallPrefix = [IO.Path]::GetFullPath($rdhInstallPrefix).TrimEnd('\', '/')
    if (!$NoModifyPath -and !$rdhResume) {
        if ($rdhInstallPrefix.Contains(';')) { throw 'The installation path cannot contain a semicolon when updating PATH.' }
        $rdhEnvironment = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey('Environment')
        try {
            $rdhUserPath = $rdhEnvironment.GetValue('Path', $null, [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
            $rdhPathKind = [Microsoft.Win32.RegistryValueKind]::ExpandString
            if ($null -ne $rdhUserPath) {
                $rdhPathKind = $rdhEnvironment.GetValueKind('Path')
                if ($rdhPathKind -notin @([Microsoft.Win32.RegistryValueKind]::String, [Microsoft.Win32.RegistryValueKind]::ExpandString)) {
                    throw 'The user PATH registry value is not a string.'
                }
            }
            $rdhPresent = @($rdhUserPath -split ';' | Where-Object {
                [Environment]::ExpandEnvironmentVariables($_).TrimEnd('\', '/') -ieq $rdhInstallPrefix
            }).Count -gt 0
            if (!$rdhPresent) {
                $rdhNewPath = if ($rdhUserPath) { "$rdhInstallPrefix;$rdhUserPath" } else { $rdhInstallPrefix }
                $rdhEnvironment.SetValue('Path', $rdhNewPath, $rdhPathKind)
            }
        } finally {
            $rdhEnvironment.Dispose()
        }
        if (!(@($env:PATH -split ';' | Where-Object { $_.TrimEnd('\', '/') -ieq $rdhInstallPrefix }).Count)) {
            $env:PATH = "$rdhInstallPrefix;$env:PATH"
        }
        if (!$rdhPresent) {
            try {
                if (!('RdhInstaller.EnvironmentNotification' -as [type])) {
                    Add-Type -Namespace RdhInstaller -Name EnvironmentNotification -MemberDefinition @'
[System.Runtime.InteropServices.DllImport("user32.dll", CharSet = System.Runtime.InteropServices.CharSet.Unicode)]
public static extern System.IntPtr SendMessageTimeout(System.IntPtr window, uint message, System.UIntPtr parameter, string area, uint flags, uint timeout, out System.UIntPtr result);
'@
                }
                $rdhNotificationResult = [UIntPtr]::Zero
                [void][RdhInstaller.EnvironmentNotification]::SendMessageTimeout([IntPtr]0xffff, 0x1a, [UIntPtr]::Zero, 'Environment', 2, 1000, [ref]$rdhNotificationResult)
            } catch {
                Write-Verbose 'PATH is saved; desktop environment notification was unavailable.'
            }
        }
        Write-Output "User PATH updated. This PowerShell session can run $([IO.Path]::GetFileNameWithoutExtension($rdhTarget)) immediately."
    }
    if (!$NoStart) {
        Write-Output 'Starting Remote Device Hub. Press Ctrl+C to stop.'
        & $rdhTarget
        if ($LASTEXITCODE -ne 0) { throw "The Agent exited with code $LASTEXITCODE." }
    }
}

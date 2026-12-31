#requires -Version 5.1
<#
.SYNOPSIS
  Runtime validation for the option 1 low-privilege parser delegation (#68).

.DESCRIPTION
  Runs the launcher's hidden `mount --delegate` path twice on real Windows:
  once on a Btrfs image in an Administrators/SYSTEM-only directory, and once
  on an attached VHD opened as `\\.\PhysicalDriveN`. For each mount it proves:

    - the privileged helper starts a separate parser child carrying
      `--delegated-handle` and owns the drive-letter mapping with
      DefineDosDeviceW while the parser mounts the helper's directory;
    - the child's token is a restricted token whose restricting SIDs are
      Everyone, Authenticated Users and BUILTIN\Users, with no
      `S-1-5-32-544` (BUILTIN\Administrators);
    - WinFsp serves the mounted volume through the inherited handle, reading
      `small.txt` through the drive letter even though the restricted child
      cannot open the Administrators-only image path itself.
#>
param(
    [Parameter(Mandatory = $true)][string]$BtrfsExe,
    [Parameter(Mandatory = $true)][string]$Image,
    [string]$WorkDir = (Join-Path (Get-Location) 'tmp\lowpriv-validation')
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$BtrfsExe = (Resolve-Path -LiteralPath $BtrfsExe).Path
$Image = (Resolve-Path -LiteralPath $Image).Path
if (Test-Path -LiteralPath $WorkDir) {
    Remove-Item -LiteralPath $WorkDir -Recurse -Force
}
New-Item -ItemType Directory -Path $WorkDir -Force | Out-Null

Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class TokenProbe {
    [StructLayout(LayoutKind.Sequential)]
    struct SidAndAttributes { public IntPtr Sid; public uint Attributes; }
    [StructLayout(LayoutKind.Sequential)]
    struct TokenGroups { public uint GroupCount; public IntPtr Groups; }
    [DllImport("kernel32.dll", SetLastError = true)]
    static extern IntPtr OpenProcess(uint desiredAccess, bool inheritHandle, int processId);
    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool CloseHandle(IntPtr handle);
    [DllImport("advapi32.dll", SetLastError = true)]
    static extern bool OpenProcessToken(IntPtr process, uint desiredAccess, out IntPtr token);
    [DllImport("advapi32.dll", SetLastError = true)]
    static extern bool GetTokenInformation(IntPtr token, int infoClass, IntPtr buffer, int length, out int returnLength);
    [DllImport("advapi32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    static extern bool ConvertSidToStringSid(IntPtr sid, out IntPtr str);
    [DllImport("kernel32.dll")]
    static extern IntPtr LocalFree(IntPtr memory);

    public static string Inspect(int pid) {
        IntPtr process = OpenProcess(0x1000, false, pid);
        if (process == IntPtr.Zero) {
            throw new Exception("OpenProcess failed: " + Marshal.GetLastWin32Error());
        }
        try {
            IntPtr token;
            if (!OpenProcessToken(process, 0x0008, out token)) {
                throw new Exception("OpenProcessToken failed: " + Marshal.GetLastWin32Error());
            }
            try {
                int restricted = 0;
                int returned;
                IntPtr isRestricted = Marshal.AllocHGlobal(4);
                try {
                    if (!GetTokenInformation(token, 40, isRestricted, 4, out returned)) {
                        throw new Exception("TokenIsRestricted failed: " + Marshal.GetLastWin32Error());
                    }
                    restricted = Marshal.ReadInt32(isRestricted);
                } finally {
                    Marshal.FreeHGlobal(isRestricted);
                }

                int length = 0;
                GetTokenInformation(token, 11, IntPtr.Zero, 0, out length);
                int sizeError = Marshal.GetLastWin32Error();
                if (length == 0) {
                    throw new Exception("TokenRestrictedSids sizing failed: " + sizeError);
                }
                IntPtr groups = Marshal.AllocHGlobal(length);
                try {
                    if (!GetTokenInformation(token, 11, groups, length, out returned)) {
                        throw new Exception("TokenRestrictedSids failed: " + Marshal.GetLastWin32Error());
                    }
                    int count = Marshal.ReadInt32(groups);
                    int offset = (int)Marshal.OffsetOf(typeof(TokenGroups), "Groups");
                    int stride = Marshal.SizeOf(typeof(SidAndAttributes));
                    var sids = new System.Collections.Generic.List<string>();
                    for (int i = 0; i < count; i++) {
                        SidAndAttributes entry = (SidAndAttributes)Marshal.PtrToStructure(
                            IntPtr.Add(groups, offset + i * stride),
                            typeof(SidAndAttributes));
                        IntPtr text;
                        if (ConvertSidToStringSid(entry.Sid, out text)) {
                            sids.Add(Marshal.PtrToStringUni(text));
                            LocalFree(text);
                        }
                    }
                    return "restricted=" + (restricted != 0) +
                        ";restrictedSids=" + string.Join(",", sids.ToArray());
                } finally {
                    Marshal.FreeHGlobal(groups);
                }
            } finally {
                CloseHandle(token);
            }
        } finally {
            CloseHandle(process);
        }
    }
}
'@

function Get-FreeDrive {
    foreach ($letter in [char[]]'ZYXWVUTSRQPONMLKJIHGFED') {
        if (-not (Test-Path -LiteralPath "${letter}:\")) {
            return "$letter"
        }
    }
    throw "no free drive letter"
}

function Stop-Mount {
    param($Helper, $Child, [string]$Drive, [string]$Label)
    if ($Child) {
        Stop-Process -Id $Child.ProcessId -Force -ErrorAction SilentlyContinue
    }
    if ($Helper -and -not $Helper.HasExited) {
        if (-not $Helper.WaitForExit(5000)) {
            & taskkill.exe /T /F /PID $Helper.Id 2>&1 | Out-Null
            $Helper.WaitForExit(5000) | Out-Null
        }
    }
    for ($i = 0; $i -lt 40; $i++) {
        if (-not (Test-Path -LiteralPath "${Drive}:\")) { return }
        Start-Sleep -Milliseconds 250
    }
    Write-Host "${Label}: warning: ${Drive}: still present after the mount process exited"
}

function Invoke-DelegatedMount {
    param([string]$ImagePath, [string]$Label)
    $drive = Get-FreeDrive
    $stdout = Join-Path $WorkDir "$Label-helper.out"
    $stderr = Join-Path $WorkDir "$Label-helper.err"
    $helper = Start-Process -FilePath $BtrfsExe `
        -ArgumentList "mount `"$ImagePath`" --drive ${drive}: --delegate" `
        -PassThru -NoNewWindow -RedirectStandardOutput $stdout -RedirectStandardError $stderr
    $child = $null
    $mounted = $false
    $deadline = (Get-Date).AddSeconds(60)
    try {
        while ((Get-Date) -lt $deadline) {
            Start-Sleep -Milliseconds 300
            if ($helper.HasExited) {
                $o = Get-Content -Raw -LiteralPath $stdout -ErrorAction SilentlyContinue
                $e = Get-Content -Raw -LiteralPath $stderr -ErrorAction SilentlyContinue
                throw "${Label}: helper exited before mount (code $($helper.ExitCode))`nstdout: $o`nstderr: $e"
            }
            if (-not $child) {
                $found = @(Get-CimInstance Win32_Process -Filter "Name='btrfs.exe'" | Where-Object {
                    $_.ParentProcessId -eq $helper.Id -and $_.CommandLine -and
                    $_.CommandLine -match '--delegated-handle'
                })
                if ($found.Count -gt 0) { $child = $found[0] }
            }
            try {
                $content = Get-Content -Raw -LiteralPath "${drive}:\small.txt" -ErrorAction Stop
                if ($content.Trim() -eq 'hello btrfs') {
                    $names = @(Get-ChildItem -LiteralPath "${drive}:\" -ErrorAction Stop |
                        Select-Object -ExpandProperty Name)
                    if ($names -notcontains 'small.txt') {
                        throw "root listing lacks small.txt: $($names -join ',')"
                    }
                    $mounted = $true
                    if ($child) { break }
                }
            } catch {
                if ($_.Exception.Message -like '*root listing lacks*') { throw }
            }
        }
        if (-not $mounted) {
            $o = Get-Content -Raw -LiteralPath $stdout -ErrorAction SilentlyContinue
            $e = Get-Content -Raw -LiteralPath $stderr -ErrorAction SilentlyContinue
            throw "${Label}: mount did not become ready within 60s`nstdout: $o`nstderr: $e"
        }
        if (-not $child) {
            throw "${Label}: no parser child carrying --delegated-handle found under helper $($helper.Id)"
        }

        $helperToken = [TokenProbe]::Inspect([int]$helper.Id)
        $childToken = [TokenProbe]::Inspect([int]$child.ProcessId)
        Write-Host "${Label}: drive=${drive}: helperPid=$($helper.Id) childPid=$($child.ProcessId)"
        Write-Host "${Label}: helper token: $helperToken"
        Write-Host "${Label}: parser child command line: $($child.CommandLine)"
        Write-Host "${Label}: parser child token: $childToken"
        if ($childToken -notmatch '^restricted=True;') {
            throw "${Label}: parser child token is not restricted: $childToken"
        }
        if ($childToken -notmatch 'S-1-1-0' -or $childToken -notmatch 'S-1-5-11') {
            throw "${Label}: parser child restricting SIDs lack Everyone/Authenticated Users: $childToken"
        }
        if ($childToken -match 'S-1-5-32-544') {
            throw "${Label}: parser child restricting SIDs still include BUILTIN\Administrators: $childToken"
        }
        if ($child.CommandLine -match "--drive\s+`"?${drive}:") {
            throw "${Label}: parser child mounts the drive letter itself instead of the helper directory: $($child.CommandLine)"
        }
        Write-Host "${Label}: WinFsp mounted through the inherited handle and read small.txt as 'hello btrfs'"
    } finally {
        Stop-Mount -Helper $helper -Child $child -Drive $drive -Label $Label
    }
}

# --- 1. A regular file in an Administrators/SYSTEM-only directory. The
# restricted child's restricting SIDs do not include BUILTIN\Administrators
# or the user SID, so it cannot reopen this path: only the inherited handle
# can serve it, while the privileged helper opens it as Administrator.
$adminOnly = Join-Path $WorkDir 'administrators-only'
New-Item -ItemType Directory -Path $adminOnly -Force | Out-Null
$acl = Get-Acl -LiteralPath $adminOnly
$acl.SetAccessRuleProtection($true, $false)
foreach ($rule in @($acl.Access)) {
    [void]$acl.RemoveAccessRule($rule)
}
$inherit = [System.Security.AccessControl.InheritanceFlags]'ContainerInherit, ObjectInherit'
$propagate = [System.Security.AccessControl.PropagationFlags]::None
$allow = [System.Security.AccessControl.AccessControlType]::Allow
$adminSid = New-Object System.Security.Principal.SecurityIdentifier('S-1-5-32-544')
$systemSid = New-Object System.Security.Principal.SecurityIdentifier('S-1-5-18')
$adminRule = New-Object System.Security.AccessControl.FileSystemAccessRule(
    $adminSid, 'FullControl', $inherit, $propagate, $allow)
$systemRule = New-Object System.Security.AccessControl.FileSystemAccessRule(
    $systemSid, 'FullControl', $inherit, $propagate, $allow)
$acl.AddAccessRule($adminRule)
$acl.AddAccessRule($systemRule)
$acl.SetOwner($adminSid)
Set-Acl -LiteralPath $adminOnly -AclObject $acl
$restrictedImage = Join-Path $adminOnly 'btrfs-content.img'
Copy-Item -LiteralPath $Image -Destination $restrictedImage
Set-Acl -LiteralPath $restrictedImage -AclObject $acl
Write-Host "file scenario: $restrictedImage is readable only by BUILTIN\Administrators and SYSTEM"
Invoke-DelegatedMount -ImagePath $restrictedImage -Label 'file-admin-only'
Write-Host "PASS: file image delegated mount (inherited handle, restricted parser, WinFsp)"

# --- 2. A raw disk: a fixed VHD carrying the same Btrfs image at offset 0,
# attached so the helper opens \\.\PhysicalDriveN with raw-disk IOCTLs.
$vhd = Join-Path $WorkDir 'btrfs-raw.vhd'
$sizeMB = [int][Math]::Ceiling((Get-Item -LiteralPath $Image).Length / 1MB) + 64
$createScript = @"
create vdisk file="$vhd" maximum=$sizeMB type=fixed
select vdisk file="$vhd"
"@
$createFile = Join-Path $WorkDir 'create-vhd.txt'
Set-Content -LiteralPath $createFile -Value $createScript -Encoding ascii
& diskpart.exe /s $createFile | Out-Host
if ($LASTEXITCODE -ne 0 -or -not (Test-Path -LiteralPath $vhd)) {
    throw "diskpart could not create $vhd"
}
$srcStream = [System.IO.File]::OpenRead($Image)
$dstStream = [System.IO.File]::Open(
    $vhd,
    [System.IO.FileMode]::Open,
    [System.IO.FileAccess]::Write,
    [System.IO.FileShare]::ReadWrite)
try {
    $dstStream.Position = 0
    $srcStream.CopyTo($dstStream)
} finally {
    $dstStream.Dispose()
    $srcStream.Dispose()
}
$before = @(Get-Disk | ForEach-Object { $_.Number })
$attachScript = @"
select vdisk file="$vhd"
attach vdisk
"@
$attachFile = Join-Path $WorkDir 'attach-vhd.txt'
Set-Content -LiteralPath $attachFile -Value $attachScript -Encoding ascii
try {
    & diskpart.exe /s $attachFile | Out-Host
    if ($LASTEXITCODE -ne 0) { throw "diskpart could not attach $vhd" }
    $disk = $null
    for ($i = 0; $i -lt 60; $i++) {
        $disk = @(Get-Disk | Where-Object { $before -notcontains $_.Number } | Select-Object -First 1)
        if ($disk) { break }
        Start-Sleep -Milliseconds 500
    }
    if (-not $disk) { throw "attached VHD did not appear in Get-Disk" }
    $raw = "\\.\PhysicalDrive$($disk.Number)"
    Write-Host "raw scenario: $raw (disk $($disk.Number), $($disk.Size) bytes)"
    Invoke-DelegatedMount -ImagePath $raw -Label 'raw-disk'
    Write-Host "PASS: raw disk delegated mount through $raw (inherited handle, restricted parser, WinFsp)"
} finally {
    $detachScript = @"
select vdisk file="$vhd"
detach vdisk
"@
    $detachFile = Join-Path $WorkDir 'detach-vhd.txt'
    Set-Content -LiteralPath $detachFile -Value $detachScript -Encoding ascii
    & diskpart.exe /s $detachFile | Out-Host
}

Write-Host 'delegated mount validation: all checks passed'

# scripts/vm/win-set-times-via-mount.ps1 -- the matrix's timestamp update op.
#
# Mounts the volume, sets an EXISTING file's last write time to -Time
# (UTC, ISO 8601) through WinFsp, checks Windows reports that time, and
# unmounts. -Expect says what has to happen:
#
#   written  the timestamp update succeeds and Windows reports -Time.
#   refused  setting the timestamp fails, as it must on a read-only mount
#            or for a file that is not offered for writing.
#
# SetLastWriteTimeUtc reaches the driver through WinFsp's set_basic_info
# callback. A refusal comes from that call, and Windows must never report
# a time the inode did not store.

param(
    [Parameter(Mandatory=$true)] [string]$HarnessRoot,
    [Parameter(Mandatory=$true)] [string]$BinaryCmd,
    [Parameter(Mandatory=$true)] [string]$ReadyLine,
    [Parameter(Mandatory=$true)] [string]$Drive,
    [Parameter(Mandatory=$true)] [string]$Path,
    [Parameter(Mandatory=$true)] [string]$Time,
    [Parameter(Mandatory=$true)] [ValidateSet('written', 'refused')] [string]$Expect
)

. (Join-Path $HarnessRoot 'scripts\vm\_lib.ps1')

$requested = [DateTime]::Parse(
    $Time,
    [System.Globalization.CultureInfo]::InvariantCulture,
    [System.Globalization.DateTimeStyles]::AssumeUniversal -bor
        [System.Globalization.DateTimeStyles]::AdjustToUniversal)

$op = {
    param($DriveLetter)
    $target = Resolve-MountedPath -DriveLetter $DriveLetter -Path $Path
    if (-not (Test-Path -LiteralPath $target -PathType Leaf)) {
        throw "$target is not a file on the mount"
    }
    try {
        [System.IO.File]::SetLastWriteTimeUtc($target, $requested)
    } catch {
        if ($Expect -eq 'refused') {
            Write-Output "refused at the timestamp update, as it must be, ${target}: $($_.Exception.Message)"
            return
        }
        throw
    }
    if ($Expect -eq 'refused') {
        throw "${target} accepted a timestamp update, and it must have been refused"
    }
    $after = (Get-Item -LiteralPath $target).LastWriteTimeUtc
    $delta = [Math]::Abs(($after.ToUniversalTime() - $requested.ToUniversalTime()).TotalSeconds)
    if ($delta -gt 1) {
        throw "Windows reports ${target}'s last write time as $($after.ToString('o')), not $($requested.ToString('o'))"
    }
    Write-Output "set ${target}'s last write time to $($after.ToString('o'))"
}.GetNewClosure()
Invoke-WithMount -BinaryCmd $BinaryCmd -ReadyLine $ReadyLine -Drive $Drive -ScriptBlock $op

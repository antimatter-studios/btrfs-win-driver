# scripts/vm/win-get-times-via-mount.ps1 -- the matrix's timestamp read op.
#
# Mounts the volume, checks Windows reports an EXISTING file's last write
# time as -Time (UTC, ISO 8601), and unmounts. Mounted again through a
# fresh driver, the timestamp has to have been stored in the inode rather
# than kept by the process that set it.

param(
    [Parameter(Mandatory=$true)] [string]$HarnessRoot,
    [Parameter(Mandatory=$true)] [string]$BinaryCmd,
    [Parameter(Mandatory=$true)] [string]$ReadyLine,
    [Parameter(Mandatory=$true)] [string]$Drive,
    [Parameter(Mandatory=$true)] [string]$Path,
    [Parameter(Mandatory=$true)] [string]$Time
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
    $after = (Get-Item -LiteralPath $target).LastWriteTimeUtc
    $delta = [Math]::Abs(($after.ToUniversalTime() - $requested.ToUniversalTime()).TotalSeconds)
    if ($delta -gt 1) {
        throw "Windows reports ${target}'s last write time as $($after.ToString('o')), not $($requested.ToString('o'))"
    }
    Write-Output "Windows reads ${target}'s last write time as $($after.ToString('o'))"
}.GetNewClosure()
Invoke-WithMount -BinaryCmd $BinaryCmd -ReadyLine $ReadyLine -Drive $Drive -ScriptBlock $op

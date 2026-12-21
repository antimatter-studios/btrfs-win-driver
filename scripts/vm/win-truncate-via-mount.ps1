# scripts/vm/win-truncate-via-mount.ps1 -- the matrix's truncate op.
#
# Mounts the volume, opens an EXISTING file for writing without
# truncating it, sets its length to -Size, flushes it through to the
# image and unmounts. The mount lifecycle is the harness's
# Invoke-WithMount, from -HarnessRoot.
#
# The flush matters: Windows writes through its cache, so without it the
# new length would reach the driver only when the lazy writer got round
# to it, which may be after the mount is gone.

param(
    [Parameter(Mandatory=$true)] [string]$HarnessRoot,
    [Parameter(Mandatory=$true)] [string]$BinaryCmd,
    [Parameter(Mandatory=$true)] [string]$ReadyLine,
    [Parameter(Mandatory=$true)] [string]$Drive,
    [Parameter(Mandatory=$true)] [string]$Path,
    [Parameter(Mandatory=$true)] [int64]$Size
)

. (Join-Path $HarnessRoot 'scripts\vm\_lib.ps1')

$op = {
    param($DriveLetter)
    $target = Resolve-MountedPath -DriveLetter $DriveLetter -Path $Path
    if (-not (Test-Path -LiteralPath $target -PathType Leaf)) {
        throw "$target is not a file on the mount"
    }
    $stream = $null
    try {
        $stream = [System.IO.File]::Open(
            $target,
            [System.IO.FileMode]::Open,
            [System.IO.FileAccess]::Write,
            [System.IO.FileShare]::Read)
        $stream.SetLength($Size)
        $stream.Flush($true)
    } finally {
        if ($stream) { $stream.Dispose() }
    }
    Write-Output "truncated ${target} to $Size bytes"
}.GetNewClosure()
Invoke-WithMount -BinaryCmd $BinaryCmd -ReadyLine $ReadyLine -Drive $Drive -ScriptBlock $op

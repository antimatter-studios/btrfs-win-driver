# Release checklist: the real-device check

The release workflow has already installed this version's x64 installer
silently on a clean runner, run the whole Windows matrix against the
installed `btrfs.exe` through WinFsp, and uninstalled it, checking nothing
was left behind. What a runner cannot do is below: a real machine, a real
disk, and a person looking at Explorer. Tick each item before announcing
the release.

## On a real Windows machine (x64, and arm64 if one is to hand)

- [ ] `winget install AntimatterStudios.btrfs-win-driver` (or the
      Setup.exe from this release) installs without a prompt beyond UAC.
- [ ] SmartScreen's warning, if the installer is unsigned, is the only
      warning shown.
- [ ] A real Btrfs image (a Linux disk image, or one made with `mkfs.btrfs`
      from a directory you know) mounts from Explorer's **Mount as btrfs**
      menu entry on the `.img`.
- [ ] Explorer lists the volume's root; a nested directory opens.
- [ ] A text file and a binary file open, and their hashes match the
      source (`Get-FileHash`).
- [ ] Ending the mount (Ctrl-C in its window) releases the drive letter.
- [ ] After a reboot **BtrfsWatcher** is installed but not running
      (auto-mount is opt-in, so no inserted disk is parsed as SYSTEM by
      default).
- [ ] Starting the watcher locally (`sc start BtrfsWatcher` or the
      **btrfs watch service** shortcut) makes a plugged-in Btrfs disk mount
      on its own on a drive letter (read-only by default) and releases it
      when removed. (The probe reads the 0x1_0048 bytes
      `BtrfsBackend::PROBE_BYTES` declares, so the 64 KiB + 0x40 magic is
      seen.)
- [ ] Uninstalling from **Settings > Apps** removes the drive-letter
      mounts, the service, the menu entry and the install folder.

## Notes

Record anything that failed, with the Windows build (`winver`), in an
issue before publishing a fix.

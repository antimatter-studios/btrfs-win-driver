### Added

- **Partitioned md/LVM disks open through `--part N`, and the Windows matrix
  mounts md and LVM volumes.** A whole-disk image whose partition holds an
  md RAID member or an LVM physical volume now resolves that layer when the
  partition is selected with `--part N`, and an unsupported or damaged layer
  reports its name for both the whole disk and a selected partition. The
  matrix mounts the md RAID fixture and the LVM logical-volume fixture through
  WinFsp, and the fixtures job covers partitioned md/LVM disks and an
  unsupported-layer refusal.

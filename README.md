# Partition Witch

A free, open-source disk and partition manager for Windows, written in Rust.

> **Status: early.** Partition Witch can create, delete, format, move, resize, split, merge, copy and change
> partitions, copy disks, migrate Windows to another disk, and convert disks between MBR and GPT. It cannot convert
> file systems yet (see [Roadmap](#roadmap)). Back up anything you care about before changing a disk.

## What it does today

- Lists every physical disk: model, serial number, firmware, bus (NVMe, SATA, USB…), SSD or HDD, logical and physical sector size.
- Reads MBR (including logical partitions in an extended partition) and GPT partition tables itself. For GPT it checks both the primary and the backup copy.
- Detects FAT12/16/32, exFAT, NTFS, ReFS, ext2/3/4, Linux swap and BitLocker. Reads the label, serial number, cluster size and used/free space directly from the on-disk structures, so it also works on partitions Windows has not mounted.
- Reads the database of a Windows dynamic disk and lists its volumes: simple, spanned, striped, mirrored or RAID-5.
- Shows a graphical map of each disk and a properties panel for every disk, partition and unallocated area, including whether each partition is aligned.
- Drive health: NVMe health log, or SATA SMART attributes with thresholds.
- Browses files on a mounted partition, read-only.
- Space analyzer: finds which folders use the most space.

Changing disks:

- Every change is queued first. The disk map shows the result straight away, and nothing is written until you click **Apply**. Undo and Discard remove queued changes.
- Initialize a disk as MBR or GPT; create, delete and delete all partitions; primary and logical partitions on MBR disks, with conversion between the two.
- Format as FAT, FAT32 (any size, including over 32 GB), exFAT or NTFS. FAT and exFAT are written by Partition Witch itself; NTFS uses Windows' formatter for now.
- Change the label, drive letter, serial number, MBR type ID or GPT type GUID; mark a partition active; hide or unhide it.
- Wipe a partition or a whole disk with zeros, ones, random data or three passes.
- Convert a disk from MBR to GPT or back without losing data: every partition stays where it is and only the partition table changes. File system types and drive letters are kept. On the way to MBR, partitions beyond the fourth become logical partitions when there is a free sector before each of them, and the Microsoft Reserved partition, which holds no files, is left out.
- Repair a GPT whose primary or backup copy is damaged, by rewriting it from the intact copy.
- Move a partition, or align it to a 1 MB boundary. Partition Witch copies the data itself and keeps a journal of its progress, so a move cut short by a crash, a power cut or an unplugged disk can be finished later. While a move runs, the partition is out of the partition table, so Windows cannot mount it half moved. A logical partition takes its extended partition along.
- Grow or shrink an NTFS partition, using Windows' own resizing, which moves files out of the way when shrinking.
- Grow or shrink a FAT12, FAT16, FAT32 or exFAT partition. Partition Witch does this itself: shrinking first copies the files that lie past the new end into free space, and growing makes the FAT larger, moving the data area along when the FAT needs the room. The switch to the new size goes through the same journal as a move, so it can be finished after a crash. A FAT volume stays within the cluster counts its FAT type allows; FAT32, for instance, needs at least 65,525 clusters. Partitions whose contents Partition Witch cannot identify can grow but not shrink; other file systems can be moved but keep their size for now.
- Split a partition: it shrinks, and a new partition, formatted if you like, takes the space it frees.
- Merge two neighbouring partitions: the files of one are copied into a folder on the other, then the first is deleted and the second grows over its space. The partition that stays needs enough free space for the files.
- Copy a partition into free space on the same disk or another one. For FAT, exFAT and NTFS only the space the files use is copied, unless you ask for every sector; other partitions are always copied sector by sector. A larger copy grows its file system to fill the space. The data is copied before the copy enters the partition table, so a copy cut short leaves nothing behind. Partitions Windows runs or starts from cannot be copied yet.
- Copy a disk onto another, replacing everything on it: the partitions keep their places and sizes, or the data partitions grow in proportion to fill a larger disk. The copy gets new disk and partition IDs, so both disks can stay connected, and an MBR disk keeps its boot code and active partition.
- Migrate Windows to another disk, replacing everything on it. The partitions Windows needs to start are copied, packed one after another: the EFI system, Microsoft Reserved, Windows and recovery partitions on GPT, or the active, Windows and recovery partitions on MBR; other partitions stay behind. Windows' own partition, and on MBR the active one, are copied from a Volume Shadow Copy snapshot, since Windows keeps them in use. The Windows partition can grow to fill the disk. Afterwards the copy's registry names its new partition as C:, and Windows' `bcdboot` builds its boot configuration. Given the partition to set up, `bcdboot` leaves the PC's firmware boot entries alone, so you choose the new disk in the boot menu yourself. Partitions encrypted with BitLocker are not migrated, since their copy would not be encrypted, and the target must be large enough without shrinking Windows' partition. A fresh EFI system partition is made on the new disk, so boot loaders of other systems are not copied with it.
- Check a file system with Windows' `chkdsk`, and run a surface test that maps unreadable areas.
- The partition Windows runs from, and the EFI partition it starts from, are protected: only their label can be changed. The disk Windows runs from cannot be converted.

## Building

Requirements: Windows 10 or 11, [Rust](https://rustup.rs) (stable, MSVC toolchain), and the Visual Studio C++ Build Tools.

```sh
cargo build --release
```

The executable is `target\release\partition-witch.exe`. It asks for administrator rights when it starts, because Windows only lets administrators read disks sector by sector.

## Testing

```sh
cargo test --workspace
```

Unit tests build disk and file system images in memory, so they need no special rights.

Integration tests create temporary VHDX virtual disks with `diskpart`. Some format them with Windows' own tools and check that Partition Witch reads them exactly as Windows reports them. Others run Partition Witch's own operations and check the result with `Get-Partition`, `Get-Volume` and `chkdsk`. They need an elevated terminal:

```sh
cargo test -p pw-ops -- --ignored --test-threads=1
```

They only ever touch the virtual disks they create, never a real disk. Recent Windows 11 builds can no longer create dynamic disks; there, add `--skip dynamic` to leave out the two tests that need one.

`crates/pw-ops/tests/migrate.rs` migrates a running Windows onto a second disk. It runs only inside a Hyper-V virtual machine, and the file explains how to set one up and start Windows from the copy afterwards.

`crates/pw-ops/tests/usb.rs` holds tests for a spare USB disk, including one where you unplug the disk in the middle of a move. They **erase** the disk whose number you put in `PW_TEST_DISK`, refuse any disk that is not on USB or holds Windows, and are skipped when the variable is not set. The file explains how to run them.

## Project layout

| Crate | Purpose |
|---|---|
| `crates/pw-core` | Block-device abstraction and shared helpers |
| `crates/pw-layout` | MBR, EBR and GPT parsing and writing, conversions between them, dynamic disk (LDM) reading |
| `crates/pw-fs` | File system detection, space accounting, FAT and exFAT formatting |
| `crates/pw-win` | Windows backend: disks, volumes, locking, drive letters, drive health |
| `crates/pw-ops` | The operation queue: planning, checking and running changes |
| `app/partition-witch` | The egui desktop application |

## Roadmap

1. **Read-only manager**: done.
2. **Basic operations**: done. Create, delete, format, label, drive letter, active/hidden flags, type ID, wipe, check file system, surface test. Every change is queued and only applied when you press Apply.
3. **Layout conversions**: done. MBR↔GPT without data loss, GPT repair, alignment check. Dynamic→basic for simple volumes is written but hidden until it is tested on a disk Windows itself made dynamic.
4. **Move and resize**: written. Move, align, grow or shrink NTFS, FAT and exFAT, split and merge, with a journal so an interrupted move or resize can resume. Being tested on real disks.
5. **Copy and convert**: in progress. Copy partition and copy disk are done; migrating Windows to another disk is done and starts on UEFI (tested in a Hyper-V VM); BIOS/MBR is not tested yet. Still to come: FAT/exFAT→NTFS, and changing the cluster size of FAT and exFAT. NTFS→FAT and changing NTFS's cluster size need an NTFS writer of our own, so they come later.
6. **Recovery and tools**: partition recovery, file recovery, rebuild MBR boot code, disk benchmark.
7. **Release**: bootable rescue media, installer, documentation.

## Clean-room policy

Partition Witch is an independent project. It aims to match the *features* that commercial partition managers offer, and it shares no code or assets with any of them.

- We never decompile, disassemble or debug other partition tools, and never copy their code, text, icons or screen layouts.
- On-disk formats are implemented from public specifications: the UEFI specification (GPT), Microsoft's published FAT and exFAT specifications, public NTFS, ext4 and Logical Disk Manager (dynamic disk) format documentation, and the Windows SDK documentation for system APIs.
- We read documentation about formats, but never copy source code from other projects, including open-source ones with incompatible licenses.

Contributions must follow the same rules.

## License

Partition Witch is free software: you can redistribute it and/or modify it under the terms of the
[GNU General Public License, version 3](LICENSE), as published by the Free Software Foundation.

It is distributed in the hope that it will be useful, but WITHOUT ANY WARRANTY; without even the implied
warranty of MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the license for details.

//! Migrates the running Windows onto another disk. Only inside a Hyper-V virtual machine: the test refuses to run
//! unless both the disk Windows runs from and the target are Hyper-V virtual disks, and it erases the target, whose
//! number is in `PW_MIGRATE_DISK`. Whether the copy starts can only be seen by starting it, which is done by hand.
//!
//! On the host, with a Windows VM named `PW` (generation 2 for UEFI and GPT, generation 1 for BIOS and MBR):
//!
//! ```text
//! New-VHD -Path C:\VMs\pw-target.vhdx -SizeBytes 80GB -Dynamic
//! Add-VMHardDiskDrive -VMName PW -Path C:\VMs\pw-target.vhdx
//! cargo test -p pw-ops --test migrate --no-run
//! ```
//!
//! Copy the test executable that cargo names into the VM, and in an elevated terminal there:
//!
//! ```text
//! $env:PW_MIGRATE_DISK = 1; .\migrate-<hash>.exe --ignored --nocapture
//! ```
//!
//! Then shut the VM down and start it from the copy, with the old disk still attached:
//!
//! ```text
//! Set-VMFirmware -VMName PW -FirstBootDevice (Get-VMHardDiskDrive -VMName PW)[1]
//! ```
//!
//! On generation 1, swap the two disks' controller locations instead. Windows should start, and in it
//! `(Get-Partition -DriveLetter C).DiskNumber` should name the copy.

use std::{env, path::Path, sync::atomic::AtomicBool};

use pw_core::MIB;
use pw_layout::{Table, types::GPT_EFI_SYSTEM};
use pw_ops::{Operation, Progress, execute, simulate};
use pw_win::{Disk, Partition, check_volume, disk_info, scan_disk, scan_disks, volumes, wait_for_volume};

fn scan(index: u32) -> Disk {
    scan_disk(disk_info(index).expect("the disk should be connected"), &volumes())
}

fn show(p: Progress) {
    eprint!("\r{:>3.0}%  {}   ", p.fraction * 100.0, p.description);
}

fn file_on(disk: u32, p: &Partition, path: &str) -> bool {
    let volume = wait_for_volume(disk, p.offset).expect("Windows should mount the copied partition");
    Path::new(&volume.guid_path).join(path).exists()
}

#[test]
#[ignore = "erases a disk; only inside a Hyper-V virtual machine"]
fn windows_migrates_to_another_disk() {
    let Ok(value) = env::var("PW_MIGRATE_DISK") else {
        eprintln!("Skipped: set PW_MIGRATE_DISK to the number of a disk in this VM that the test may erase.");
        return;
    };
    let target: u32 = value.trim().parse().expect("PW_MIGRATE_DISK must be a disk number");
    let disks = scan_disks();
    let system = disks.iter().find(|d| d.has_system()).expect("the disk Windows runs from");
    for d in [system, &scan(target)] {
        assert!(
            d.info.model.contains("Virtual Disk"),
            "disk {} is not a Hyper-V virtual disk, so this is not a VM and the test leaves everything alone",
            d.info.index
        );
    }
    assert_ne!(system.info.index, target, "PW_MIGRATE_DISK names the disk Windows runs from");

    let op = Operation::MigrateOs { from_disk: system.info.index, disk: target, fit: true };
    let planned = simulate(&disks, std::slice::from_ref(&op)).expect("the plan should be valid");
    let planned = planned.iter().find(|d| d.info.index == target).unwrap();
    execute(&[op], &mut show, &AtomicBool::new(false)).expect("the migration should succeed");
    eprintln!();

    let copy = scan(target);
    let layout = |d: &Disk| d.partitions.iter().map(|p| (p.offset / MIB, p.size / MIB)).collect::<Vec<_>>();
    assert_eq!(layout(&copy), layout(planned), "partitions in MiB");
    let windows = copy
        .partitions
        .iter()
        .find(|p| {
            p.fs.as_ref().is_ok_and(|f| f.kind == pw_fs::FsKind::Ntfs)
                && file_on(target, p, r"Windows\System32\ntoskrnl.exe")
        })
        .expect("a copy of Windows");
    let volume = wait_for_volume(target, windows.offset).unwrap();
    assert!(volume.letter().is_none(), "the copy keeps no drive letter");
    let (clean, report) = check_volume(&volume, false).unwrap();
    assert!(clean, "chkdsk found problems in the copy of Windows:\n{report}");

    let gpt = matches!(copy.table, Ok(Table::Gpt(_)));
    let system_partition = copy
        .partitions
        .iter()
        .find(|p| match &p.entry {
            pw_layout::PartitionEntry::Gpt(g) => g.type_guid == GPT_EFI_SYSTEM,
            pw_layout::PartitionEntry::Mbr(m) => m.bootable,
        })
        .expect("a partition the copy starts from");
    let boot_files: &[&str] =
        if gpt { &[r"EFI\Microsoft\Boot\BCD", r"EFI\Boot\bootx64.efi"] } else { &[r"Boot\BCD", "bootmgr"] };
    for file in boot_files {
        assert!(file_on(target, system_partition, file), "{file} is missing from the copy's system partition");
    }
    eprintln!("Done. Shut the VM down and start it from disk {target}, as this file explains.");
}

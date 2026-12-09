//! Destructive tests on a real USB disk, for what virtual disks cannot show: long moves at real speed, and a move cut
//! short by unplugging the disk. They erase the disk whose number is in `PW_TEST_DISK`, and skip when it is not set.
//! They need an elevated terminal:
//!
//! ```text
//! $env:PW_TEST_DISK = 2; cargo test -p pw-ops --test usb -- --ignored --nocapture
//! ```
//!
//! The unplug test has two halves, which also need `PW_TEST_UNPLUG=1` and run one at a time: `unplug_1`, during
//! which you unplug the disk, then `unplug_2` once it is plugged back in.

use std::{
    env,
    fs::File,
    io::{Read, Write},
    sync::atomic::AtomicBool,
    thread,
    time::Duration,
};

use pw_core::{GIB, MIB};
use pw_layout::{Style, Table};
use pw_ops::{FormatSpec, FsChoice, Operation, Progress, execute, interrupted_move, resume_move};
use pw_win::{Disk, Volume, check_volume, disk_info, scan_disk, volumes, wait_for_volume};

const DATA_FILE: &str = "pw-data.bin";
const DATA_BYTES: u64 = GIB;

/// The disk these tests may erase, or `None` to skip them. Anything but a USB disk without Windows on it is refused.
fn test_disk() -> Option<u32> {
    let Ok(value) = env::var("PW_TEST_DISK") else {
        eprintln!("Skipped: set PW_TEST_DISK to the number of a USB disk these tests may erase.");
        return None;
    };
    let index = value.trim().parse().expect("PW_TEST_DISK must be a disk number");
    let disk = scan(index);
    assert_eq!(disk.info.bus, "USB", "disk {index} is not a USB disk, so the tests leave it alone");
    assert!(!disk.has_system(), "Windows runs from disk {index}");
    assert!(disk.info.size >= 32 * GIB, "disk {index} is too small for these tests");
    Some(index)
}

fn unplug_enabled() -> bool {
    let enabled = env::var("PW_TEST_UNPLUG").is_ok();
    if !enabled {
        eprintln!("Skipped: set PW_TEST_UNPLUG=1 and run this half of the unplug test on its own.");
    }
    enabled
}

fn scan(index: u32) -> Disk {
    scan_disk(disk_info(index).expect("the disk should be connected"), &volumes())
}

fn show(p: Progress) {
    eprint!("\r{:>3.0}%  {}   ", p.fraction * 100.0, p.description);
}

fn run(ops: &[Operation]) -> Result<(), String> {
    let result = execute(ops, &mut show, &AtomicBool::new(false));
    eprintln!();
    result
}

fn resize(disk: u32, offset: u64, new_offset: u64, new_size: u64) -> Operation {
    Operation::Resize { disk, offset, new_offset, new_size }
}

/// Erases the disk and leaves one NTFS partition of `size`, 1 MiB in, with no drive letter.
fn fresh_partition(index: u32, label: &str, size: u64) -> Volume {
    let disk = scan(index);
    let mut ops = Vec::new();
    match disk.table {
        Ok(Table::Uninitialized) => ops.push(Operation::Initialize { disk: index, style: Style::Gpt }),
        Ok(Table::Mbr(_)) => {
            ops.push(Operation::DeleteAll { disk: index });
            ops.push(Operation::ConvertStyle { disk: index, style: Style::Gpt });
        }
        _ => ops.push(Operation::DeleteAll { disk: index }),
    }
    ops.push(Operation::Create {
        disk: index,
        offset: MIB,
        size,
        logical: false,
        format: Some(FormatSpec { fs: FsChoice::Ntfs, label: label.into(), cluster_size: None }),
        letter: None,
    });
    run(&ops).expect("the test partition should be created");
    wait_for_volume(index, MIB).expect("Windows should mount the test partition")
}

/// One MiB of the data file: a different pseudo-random block for each `n`.
fn block(n: u64) -> Vec<u8> {
    let mut x = n.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..MIB / 8)
        .flat_map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x.to_le_bytes()
        })
        .collect()
}

fn write_data(volume: &Volume) {
    let mut file = File::create(format!("{}{DATA_FILE}", volume.guid_path)).unwrap();
    for n in 0..DATA_BYTES / MIB {
        file.write_all(&block(n)).unwrap();
    }
    file.sync_all().unwrap();
}

/// Checks that the partition at `offset` mounts, holds the data file unchanged, and is clean by `chkdsk`.
fn assert_intact(index: u32, offset: u64) {
    thread::sleep(Duration::from_secs(2));
    let volume = wait_for_volume(index, offset).expect("Windows should mount the moved partition");
    let mut file = File::open(format!("{}{DATA_FILE}", volume.guid_path)).unwrap();
    let mut buf = vec![0; MIB as usize];
    for n in 0..DATA_BYTES / MIB {
        file.read_exact(&mut buf).unwrap();
        assert!(buf == block(n), "MiB {n} of the data file changed");
    }
    let (clean, report) = check_volume(&volume, false).unwrap();
    assert!(clean, "chkdsk found problems:\n{report}");
}

#[test]
#[ignore = "erases the USB disk named by PW_TEST_DISK"]
fn usb_large_moves_keep_data() {
    let Some(d) = test_disk() else { return };
    let size = 4 * GIB;
    write_data(&fresh_partition(d, "PWMOVE", size));

    let far = MIB + 3 * GIB;
    run(&[resize(d, MIB, far, size)]).expect("a long move should succeed");
    assert_intact(d, far);
    run(&[resize(d, far, far - MIB / 2, size)]).expect("a short move should succeed");
    assert_intact(d, far - MIB / 2);
    run(&[resize(d, far - MIB / 2, far, size)]).expect("aligning should succeed");
    assert_intact(d, far);
}

#[test]
#[ignore = "erases the USB disk named by PW_TEST_DISK; unplug the disk while it runs"]
fn usb_unplug_1_cut_a_move_short() {
    if !unplug_enabled() {
        return;
    }
    let Some(d) = test_disk() else { return };
    assert!(interrupted_move().is_none(), "finish or forget the earlier interrupted move first");
    let size = 20 * GIB;
    let volume = fresh_partition(d, "PWUNPLUG", size);
    eprintln!("Writing 1 GB of test data. Do not unplug the disk yet.");
    write_data(&volume);

    eprintln!("\n>>> UNPLUG THE DISK NOW, while the move below is running and before it reaches 100%. <<<\n");
    let stopped = run(&[resize(d, MIB, 2 * MIB, size)]).expect_err("the move finished before the disk was unplugged");
    let found = interrupted_move().expect("the move's journal should remain");
    eprintln!("The move stopped: {stopped}\n\n{}\n", found.description);
    eprintln!("Plug the disk back in, check its number, then run usb_unplug_2_finish_the_move.");
}

#[test]
#[ignore = "needs the USB disk of usb_unplug_1 plugged back in"]
fn usb_unplug_2_finish_the_move() {
    if !unplug_enabled() {
        return;
    }
    let found = interrupted_move().expect("no move was interrupted: run usb_unplug_1 first");
    assert!(found.resumable, "{}", found.description);
    eprintln!("{}", found.description);
    let finished = resume_move(&mut show, &AtomicBool::new(false));
    eprintln!();
    finished.expect("the move should finish");
    assert!(interrupted_move().is_none());
    let Some(d) = test_disk() else { return };
    assert_intact(d, 2 * MIB);
}

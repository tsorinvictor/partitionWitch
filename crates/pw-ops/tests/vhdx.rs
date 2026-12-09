//! Runs Partition Witch against throwaway VHDX disks and checks the results with Windows' own tools.
//! Real disks are never touched. Needs an elevated shell: `cargo test -p pw-ops -- --ignored --test-threads=1`.

use std::{env, fs, path::PathBuf, process::Command, sync::atomic::AtomicBool, thread, time::Duration};

use pw_core::{BlockDevice, MIB};
use pw_fs::FsKind;
use pw_layout::{Style, Table};
use pw_ops::{FormatSpec, FsChoice, Operation, WipeMethod, execute, interrupted_move, resume_move, simulate};
use pw_win::{Disk, WinDisk, check_volume, disk_info, free_letters, scan_disk, volumes};

const DISK_MB: u32 = 512;

fn run(program: &str, args: &[&str]) -> String {
    let out = Command::new(program).args(args).output().expect("failed to start process");
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(out.status.success(), "{program} failed:\n{stdout}\n{}", String::from_utf8_lossy(&out.stderr));
    stdout
}

fn diskpart(script: &str) -> String {
    let file = env::temp_dir().join(format!("pw-diskpart-{}.txt", std::process::id()));
    fs::write(&file, script).unwrap();
    let out = run("diskpart", &["/s", file.to_str().unwrap()]);
    fs::remove_file(file).ok();
    out
}

fn powershell(command: &str) -> String {
    run("powershell", &["-NoProfile", "-NonInteractive", "-Command", command])
}

struct TestDisk {
    path: PathBuf,
    index: u32,
}

impl TestDisk {
    fn create(name: &str, layout: &str) -> Self {
        let path = env::temp_dir().join(format!("pw-test-{name}-{}.vhdx", std::process::id()));
        // Exists before any step can panic, so Drop always detaches and deletes the VHDX.
        let mut disk = Self { path, index: u32::MAX };
        let p = disk.path.display().to_string();
        diskpart(&format!(
            "create vdisk file=\"{p}\" maximum={DISK_MB} type=expandable\nselect vdisk file=\"{p}\"\nattach vdisk\nonline disk noerr\n{layout}\n"
        ));
        let number = powershell(&format!("(Get-DiskImage -ImagePath '{p}' | Get-Disk).Number"));
        disk.index = number.trim().parse().expect("attached VHDX has no disk number");
        thread::sleep(Duration::from_secs(3));
        disk
    }
}

impl Drop for TestDisk {
    fn drop(&mut self) {
        let script = format!("select vdisk file=\"{}\"\ndetach vdisk noerr\n", self.path.display());
        // A panic here while a failing test unwinds would abort the run and lose the test's own message.
        std::panic::catch_unwind(|| diskpart(&script)).ok();
        fs::remove_file(&self.path).ok();
    }
}

struct WindowsView {
    offset: u64,
    size: u64,
    fs: String,
    label: String,
    total: Option<u64>,
    free: Option<u64>,
}

fn windows_view(index: u32) -> Vec<WindowsView> {
    let out = powershell(&format!(
        "Get-Disk -Number {index} | Get-Partition | Where-Object MbrType -notin 5, 15 | ForEach-Object {{ \
           $v = $_ | Get-Volume -ErrorAction SilentlyContinue; \
           '{{0}}|{{1}}|{{2}}|{{3}}|{{4}}|{{5}}' -f $_.Offset, $_.Size, $v.FileSystem, $v.FileSystemLabel, $v.Size, $v.SizeRemaining }}"
    ));
    out.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            let f: Vec<&str> = l.trim().split('|').collect();
            WindowsView {
                offset: f[0].parse().unwrap(),
                size: f[1].parse().unwrap(),
                fs: f[2].to_string(),
                label: f[3].to_string(),
                total: f[4].parse().ok(),
                free: f[5].parse().ok(),
            }
        })
        .collect()
}

fn windows_fs_name(kind: FsKind) -> &'static str {
    match kind {
        FsKind::Fat12 | FsKind::Fat16 => "FAT",
        other => other.name(),
    }
}

/// Free bytes per the NTFS bitmap. Get-Volume's SizeRemaining is lower: it also subtracts NTFS's reserved clusters.
fn ntfs_free_bytes(volume_path: &str) -> u64 {
    let out = run("fsutil", &["fsinfo", "ntfsinfo", volume_path]);
    let field = |name: &str| -> u64 {
        let line = out.lines().find(|l| l.trim_start().starts_with(name)).unwrap_or_else(|| {
            panic!(
                "no {name} in:
{out}"
            )
        });
        let value = line.split_once(':').unwrap().1.split('(').next().unwrap();
        value.chars().filter(char::is_ascii_digit).collect::<String>().parse().unwrap()
    };
    field("Free Clusters") * field("Bytes Per Cluster")
}

fn close(ours: u64, theirs: u64) -> bool {
    ours.abs_diff(theirs) <= (theirs / 100).max(1024 * 1024)
}

fn assert_matches_windows(index: u32) {
    flush(index);
    let ours = scan(index);
    ours.table.as_ref().expect("partition table should be readable");
    let theirs = windows_view(index);
    let offsets = |mut o: Vec<(u64, u64)>| {
        o.sort_unstable();
        o.iter().map(|(a, b)| format!("{}+{}", a / MIB, b / MIB)).collect::<Vec<_>>()
    };
    assert_eq!(
        offsets(ours.partitions.iter().map(|p| (p.offset, p.size)).collect()),
        offsets(theirs.iter().map(|w| (w.offset, w.size)).collect()),
        "partitions in MiB, ours then Windows'"
    );

    for w in &theirs {
        let p = ours.partitions.iter().find(|p| p.offset == w.offset).expect("partition at Windows' offset");
        assert_eq!(p.size, w.size, "size of partition at {}", w.offset);
        if w.fs.is_empty() {
            continue;
        }
        let fs = p.fs.as_ref().expect("file system should be readable");
        assert_eq!(windows_fs_name(fs.kind), w.fs, "file system at {}", w.offset);
        assert_eq!(fs.label.as_deref().unwrap_or(""), w.label, "label at {}", w.offset);
        let volume = p.volume.as_ref().expect("partition should map to its Windows volume");
        let total = w.total.unwrap();
        let free = if w.fs == "NTFS" { ntfs_free_bytes(&volume.guid_path) } else { w.free.unwrap() };
        let our_total = fs.total_bytes.unwrap();
        let our_used = fs.used_bytes.unwrap();
        assert!(close(our_total, total), "{} capacity: ours {our_total}, Windows {total}", w.label);
        assert!(close(our_used, total - free), "{} used: ours {our_used}, Windows {}", w.label, total - free);
    }
}

#[test]
#[ignore = "needs administrator rights and diskpart"]
fn gpt_disk_matches_windows() {
    let disk = TestDisk::create(
        "gpt",
        "convert gpt\n\
         create partition efi size=100\nformat quick fs=fat32 label=EFITEST\n\
         create partition primary size=64\nformat quick fs=fat label=FAT16TEST\nremove noerr\n\
         create partition primary size=100\nformat quick fs=exfat label=EXFATTEST\nremove noerr\n\
         create partition primary\nformat quick fs=ntfs label=NTFSTEST\nremove noerr",
    );
    assert_matches_windows(disk.index);
}

#[test]
#[ignore = "needs administrator rights and diskpart"]
fn mbr_disk_with_logical_partitions_matches_windows() {
    let disk = TestDisk::create(
        "mbr",
        "convert mbr\n\
         create partition primary size=100\nformat quick fs=ntfs label=PRIMARY\nactive\nremove noerr\n\
         create partition extended\n\
         create partition logical size=100\nformat quick fs=fat32 label=LOGICAL1\nremove noerr\n\
         create partition logical\nformat quick fs=exfat label=LOGICAL2\nremove noerr",
    );
    assert_matches_windows(disk.index);
}

/// Makes Windows write out cached file system metadata, which we read straight from the disk.
fn flush(index: u32) {
    for v in volumes().iter().filter(|v| v.extents.iter().any(|e| e.disk == index)) {
        let path = v.guid_path.trim_end_matches('\\');
        if let Ok(f) = fs::OpenOptions::new().read(true).write(true).open(path) {
            f.sync_all().ok();
        }
    }
}

fn scan(index: u32) -> Disk {
    scan_disk(disk_info(index).unwrap(), &volumes())
}

fn spec(fs: FsChoice, label: &str) -> Option<FormatSpec> {
    Some(FormatSpec { fs, label: label.into(), cluster_size: None })
}

fn create(disk: u32, offset_mib: u64, size_mib: u64, logical: bool, format: Option<FormatSpec>) -> Operation {
    Operation::Create { disk, offset: offset_mib * MIB, size: size_mib * MIB, logical, format, letter: None }
}

/// Plans `ops`, runs them, and checks that the disk ended up as planned, that Windows agrees, and that chkdsk
/// finds every file system clean.
fn run_ops(index: u32, ops: &[Operation]) -> Disk {
    run_ops_on(&[index], ops).remove(0)
}

/// Like `run_ops`, for operations that span the disks `indices`.
fn run_ops_on(indices: &[u32], ops: &[Operation]) -> Vec<Disk> {
    let disks: Vec<Disk> = indices.iter().map(|&i| scan(i)).collect();
    let planned = simulate(&disks, ops).expect("the plan should be valid");
    execute(ops, &mut |_| {}, &AtomicBool::new(false)).expect("the operations should succeed");
    thread::sleep(Duration::from_secs(2));
    indices.iter().zip(&planned).map(|(&index, planned)| check_as_planned(index, planned)).collect()
}

fn check_as_planned(index: u32, planned: &Disk) -> Disk {
    flush(index);
    let real = scan(index);
    let layout = |d: &Disk| d.partitions.iter().map(|p| (p.offset, p.size)).collect::<Vec<_>>();
    assert_eq!(layout(&real), layout(planned), "partitions");
    for (r, p) in real.partitions.iter().zip(&planned.partitions) {
        let (r_fs, p_fs) = (r.fs.as_ref().unwrap(), p.fs.as_ref().unwrap());
        if p_fs.kind == FsKind::Unknown {
            continue;
        }
        assert_eq!((r_fs.kind, &r_fs.label), (p_fs.kind, &p_fs.label), "file system at {}", r.offset);
        if p_fs.serial.is_some() {
            assert_eq!(r_fs.serial, p_fs.serial, "serial number at {}", r.offset);
        }
        let letter = |v: &Option<pw_win::Volume>| v.as_ref().and_then(|v| v.letter().map(str::to_string));
        assert_eq!(letter(&r.volume), letter(&p.volume), "drive letter at {}", r.offset);
        if let Some(volume) = &r.volume {
            let (clean, report) = check_volume(volume, false).unwrap();
            assert!(clean, "chkdsk found problems at {}:\n{report}", r.offset);
        }
    }
    assert_matches_windows(index);
    real
}

fn windows_partition(index: u32, offset: u64, property: &str) -> String {
    powershell(&format!("(Get-Partition -DiskNumber {index} | Where-Object Offset -eq {offset}).{property}"))
        .trim()
        .to_string()
}

#[test]
#[ignore = "needs administrator rights and diskpart"]
fn gpt_operations() {
    let disk = TestDisk::create("ops-gpt", "");
    let d = disk.index;
    run_ops(
        d,
        &[
            Operation::Initialize { disk: d, style: Style::Gpt },
            create(d, 1, 100, false, spec(FsChoice::Fat32, "pw fat32")),
            create(d, 101, 100, false, spec(FsChoice::ExFat, "PW exFAT")),
            create(d, 201, 150, false, spec(FsChoice::Ntfs, "PW NTFS")),
            create(d, 351, 60, false, spec(FsChoice::Fat, "PW FAT16")),
        ],
    );
    assert_eq!(powershell(&format!("(Get-Disk -Number {d}).PartitionStyle")).trim(), "GPT");

    let letter = *free_letters().last().expect("a free drive letter");
    run_ops(
        d,
        &[
            Operation::SetLabel { disk: d, offset: MIB, label: "renamed".into() },
            Operation::SetSerial { disk: d, offset: MIB, serial: 0x1234_ABCD },
            Operation::SetSerial { disk: d, offset: 101 * MIB, serial: 0x0BAD_F00D },
            Operation::SetSerial { disk: d, offset: 201 * MIB, serial: 0xCAFE_0001 },
            Operation::Format { disk: d, offset: 351 * MIB, spec: spec(FsChoice::ExFat, "REFORMAT").unwrap() },
            Operation::SetLetter { disk: d, offset: 201 * MIB, letter: Some(letter) },
        ],
    );
    run_ops(
        d,
        &[
            Operation::SetLetter { disk: d, offset: 201 * MIB, letter: None },
            Operation::SetHidden { disk: d, offset: 101 * MIB, hidden: true },
            Operation::Delete { disk: d, offset: MIB },
        ],
    );
    assert_eq!(windows_partition(d, 101 * MIB, "IsHidden"), "True");

    let all = run_ops(
        d,
        &[
            Operation::WipePartition { disk: d, offset: 351 * MIB, method: WipeMethod::Random },
            Operation::DeleteAll { disk: d },
        ],
    );
    assert!(all.partitions.is_empty());
}

#[test]
#[ignore = "needs administrator rights and diskpart"]
fn mbr_operations() {
    let disk = TestDisk::create("ops-mbr", "");
    let d = disk.index;
    let planned = run_ops(
        d,
        &[
            Operation::Initialize { disk: d, style: Style::Mbr },
            create(d, 1, 100, false, spec(FsChoice::Ntfs, "PRIMARY")),
            create(d, 101, 100, true, spec(FsChoice::Fat32, "LOGICAL1")),
            create(d, 201, 100, true, spec(FsChoice::ExFat, "LOGICAL2")),
            create(d, 301, 100, true, None),
            Operation::SetActive { disk: d, offset: MIB, active: true },
        ],
    );
    assert_eq!(powershell(&format!("(Get-Disk -Number {d}).PartitionStyle")).trim(), "MBR");
    assert_eq!(windows_partition(d, MIB, "IsActive"), "True");
    let logicals: Vec<u64> = planned.partitions[1..].iter().map(|p| p.offset).collect();
    assert_eq!(logicals, [102 * MIB, 202 * MIB, 302 * MIB], "each logical partition follows its 1 MiB EBR");

    run_ops(
        d,
        &[
            Operation::Format { disk: d, offset: 302 * MIB, spec: spec(FsChoice::Fat32, "LAST").unwrap() },
            Operation::SetHidden { disk: d, offset: 102 * MIB, hidden: true },
            Operation::SetMbrType { disk: d, offset: 202 * MIB, type_id: 0x07 },
            Operation::SetSerial { disk: d, offset: MIB, serial: 0xDEAD_BEEF },
            Operation::ToPrimary { disk: d, offset: 302 * MIB },
        ],
    );
    assert_eq!(windows_partition(d, 102 * MIB, "MbrType"), "28");
    assert_eq!(windows_partition(d, 302 * MIB, "MbrType"), "12");

    run_ops(
        d,
        &[Operation::ToLogical { disk: d, offset: 302 * MIB }, Operation::Delete { disk: d, offset: 202 * MIB }],
    );
    let wiped = run_ops(d, &[Operation::WipeDisk { disk: d, method: WipeMethod::Zeros }]);
    assert!(wiped.partitions.is_empty());
    assert_eq!(powershell(&format!("(Get-Disk -Number {d}).PartitionStyle")).trim(), "RAW");
}

fn style(index: u32) -> String {
    powershell(&format!("(Get-Disk -Number {index}).PartitionStyle")).trim().to_string()
}

const MARKER: &str = "Partition Witch was here";

fn write_marker(letter: char) {
    powershell(&format!(r"Set-Content -Path '{letter}:\pw-marker.txt' -Value '{MARKER}'"));
}

fn assert_marker(letter: char) {
    let text = powershell(&format!(r"Get-Content -Path '{letter}:\pw-marker.txt'"));
    assert_eq!(text.trim(), MARKER, "the file written before the change");
}

#[test]
#[ignore = "needs administrator rights and diskpart"]
fn mbr_to_gpt_and_back_keeps_data() {
    let disk = TestDisk::create(
        "convert",
        "convert mbr\n\
         create partition primary size=100\nformat quick fs=ntfs label=PRIMARY\nremove noerr\n\
         create partition extended\n\
         create partition logical size=80\nformat quick fs=fat32 label=LOGICAL1\nremove noerr\n\
         create partition logical size=80\nformat quick fs=exfat label=LOGICAL2\nremove noerr\n\
         create partition logical size=80\nformat quick fs=ntfs label=LOGICAL3\nremove noerr\n\
         create partition logical size=80\nformat quick fs=fat label=LOGICAL4\nremove noerr",
    );
    let d = disk.index;
    let before = scan(d);
    let fat32 = before.partitions[1].offset;
    let letter = *free_letters().last().expect("a free drive letter");
    run_ops(d, &[Operation::SetLetter { disk: d, offset: fat32, letter: Some(letter) }]);
    write_marker(letter);

    let gpt = run_ops(d, &[Operation::ConvertStyle { disk: d, style: Style::Gpt }]);
    assert_eq!(style(d), "GPT");
    assert_marker(letter);
    let layout = |disk: &Disk| disk.partitions.iter().map(|p| (p.offset, p.size)).collect::<Vec<_>>();
    assert_eq!(layout(&gpt), layout(&before), "no partition moved");

    let mbr = run_ops(d, &[Operation::ConvertStyle { disk: d, style: Style::Mbr }]);
    assert_eq!(style(d), "MBR");
    assert_marker(letter);
    assert_eq!(layout(&mbr), layout(&before));
    assert_eq!(windows_partition(d, fat32, "MbrType"), "12", "FAT32 gets its own type back");
}

fn dynamic_volumes_become_partitions(name: &str, style_command: &str, expected_style: &str) {
    let letter = *free_letters().last().expect("a free drive letter");
    let disk = TestDisk::create(
        name,
        &format!(
            "{style_command}\nconvert dynamic\n\
             create volume simple size=100\nformat quick fs=ntfs label=DYNAMIC1\nassign letter={letter}\n\
             create volume simple size=100\nformat quick fs=fat32 label=DYNAMIC2\nremove noerr"
        ),
    );
    let d = disk.index;
    let dynamic = scan(d);
    let volumes = &dynamic.dynamic.as_ref().expect("a dynamic disk").as_ref().expect("a readable database").ldm.volumes;
    assert_eq!(volumes.len(), 2, "{volumes:?}");
    write_marker(letter);

    let basic = run_ops(d, &[Operation::ToBasic { disk: d }]);
    assert!(basic.dynamic.is_none());
    assert_eq!(style(d), expected_style);
    let labels: Vec<_> = basic.partitions.iter().filter_map(|p| p.fs.as_ref().ok()?.label.clone()).collect();
    assert_eq!(labels, ["DYNAMIC1", "DYNAMIC2"]);
    assert_marker(letter);
}

#[test]
#[ignore = "needs administrator rights and a Windows that can still create dynamic disks"]
fn dynamic_mbr_disk_becomes_basic() {
    dynamic_volumes_become_partitions("dynamic-mbr", "convert mbr", "MBR");
}

#[test]
#[ignore = "needs administrator rights and a Windows that can still create dynamic disks"]
fn dynamic_gpt_disk_becomes_basic() {
    dynamic_volumes_become_partitions("dynamic-gpt", "convert gpt", "GPT");
}

fn resize(disk: u32, offset: u64, new_offset: u64, new_size: u64) -> Operation {
    Operation::Resize { disk, offset, new_offset, new_size }
}

/// The offset and size of the partition labelled `label`.
fn labelled(index: u32, label: &str) -> (u64, u64) {
    let p = scan(index)
        .partitions
        .into_iter()
        .find(|p| p.fs.as_ref().ok().and_then(|f| f.label.as_deref()) == Some(label))
        .unwrap_or_else(|| panic!("no partition labelled {label}"));
    (p.offset, p.size)
}

#[test]
#[ignore = "needs administrator rights and diskpart"]
fn partitions_move_resize_and_align_keeping_their_data() {
    let letters = free_letters();
    let (a, b) = (letters[letters.len() - 1], letters[letters.len() - 2]);
    let disk = TestDisk::create(
        "move",
        &format!(
            "convert gpt\n\
             create partition primary size=100\nformat quick fs=ntfs label=MOVENTFS\nassign letter={a}\n\
             create partition primary size=60\nformat quick fs=fat32 label=MOVEFAT\nassign letter={b}\n\
             create partition primary size=60\nformat quick fs=exfat label=MOVEEXFAT\nremove noerr"
        ),
    );
    let d = disk.index;
    write_marker(a);
    write_marker(b);
    let (ntfs, _) = labelled(d, "MOVENTFS");
    let (fat, fat_size) = labelled(d, "MOVEFAT");
    let (exfat, exfat_size) = labelled(d, "MOVEEXFAT");

    run_ops(d, &[resize(d, exfat, exfat + 50 * MIB, exfat_size)]);
    run_ops(d, &[resize(d, fat, fat + MIB / 2, fat_size)]);
    assert_marker(b);
    run_ops(d, &[resize(d, fat + MIB / 2, fat + MIB, fat_size)]);
    assert_marker(b);
    let ntfs_moved = ntfs + 10 * MIB;
    let done = run_ops(d, &[resize(d, ntfs, ntfs, 60 * MIB), resize(d, ntfs, ntfs_moved, 90 * MIB)]);
    assert_eq!(done.partitions.iter().find(|p| p.offset == ntfs_moved).map(|p| p.size), Some(90 * MIB));
    assert_marker(a);
}

#[test]
#[ignore = "needs administrator rights and diskpart"]
fn a_logical_partition_moves_with_its_extended_partition() {
    let letter = *free_letters().last().expect("a free drive letter");
    let disk = TestDisk::create(
        "move-mbr",
        &format!(
            "convert mbr\n\
             create partition primary size=50\nformat quick fs=ntfs label=FIRST\nremove noerr\n\
             create partition extended size=150 offset=71680\n\
             create partition logical size=80\nformat quick fs=ntfs label=LOGICAL\nassign letter={letter}"
        ),
    );
    let d = disk.index;
    write_marker(letter);
    let (logical, _) = labelled(d, "LOGICAL");
    let before = scan(d);
    let (start, _) = before.table.as_ref().unwrap().room(logical / 512, before.geometry()).unwrap();
    let new_offset = (start * 512).next_multiple_of(MIB);

    let done = run_ops(d, &[resize(d, logical, new_offset, 200 * MIB)]);
    assert_marker(letter);
    let Ok(Table::Mbr(mbr)) = &done.table else { panic!("expected MBR") };
    let extended = mbr.extended().expect("an extended partition");
    assert!(
        extended.first_lba * 512 < new_offset
            && (extended.first_lba + extended.sectors) * 512 >= new_offset + 200 * MIB
    );
}

#[test]
#[ignore = "needs administrator rights and diskpart"]
fn an_interrupted_move_is_finished_later() {
    let letter = *free_letters().last().expect("a free drive letter");
    let disk = TestDisk::create(
        "resume",
        &format!(
            "convert gpt\ncreate partition primary size=200\nformat quick fs=ntfs label=RESUME\nassign letter={letter}"
        ),
    );
    let d = disk.index;
    write_marker(letter);
    let (offset, size) = labelled(d, "RESUME");

    let cancel = AtomicBool::new(false);
    let stop_after_first_chunk = &mut |p: pw_ops::Progress| {
        if p.fraction > 0.0 && p.fraction < 1.0 {
            cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    };
    let stopped = execute(&[resize(d, offset, offset + MIB, size)], stop_after_first_chunk, &cancel);
    assert!(stopped.unwrap_err().contains("Stopped in the middle"));
    let found = interrupted_move().expect("the move's journal");
    assert!(found.resumable, "{}", found.description);
    assert!(scan(d).partitions.iter().all(|p| p.offset != offset), "the half-moved partition is out of the table");
    assert!(execute(&[], &mut |_| {}, &AtomicBool::new(false)).is_err(), "other changes wait for the move");

    resume_move(&mut |_| {}, &AtomicBool::new(false)).expect("the move should finish");
    assert!(interrupted_move().is_none());
    thread::sleep(Duration::from_secs(2));
    assert_eq!(labelled(d, "RESUME"), (offset + MIB, size));
    assert_marker(letter);
    let moved = scan(d).partitions.into_iter().find(|p| p.offset == offset + MIB).unwrap();
    let (clean, report) = check_volume(moved.volume.as_ref().expect("a mounted volume"), false).unwrap();
    assert!(clean, "chkdsk found problems:\n{report}");
    assert_matches_windows(d);
}

#[test]
#[ignore = "needs administrator rights and diskpart"]
fn damaged_gpt_is_repaired() {
    let disk = TestDisk::create(
        "repair",
        "convert gpt\ncreate partition primary size=100\nformat quick fs=ntfs label=REPAIR\nremove noerr",
    );
    let d = disk.index;
    let last_sector = scan(d).geometry().total_sectors - 1;
    for lba in [1, last_sector] {
        let raw = WinDisk::open_writable(d).unwrap();
        raw.write_at(lba * 512, &[0; 512]).unwrap();
        let Ok(Table::Gpt(gpt)) = scan(d).table else { panic!("the other copy should still be read") };
        assert!(!(gpt.primary_ok && gpt.backup_ok), "header at sector {lba} should read as damaged");

        let repaired = run_ops(d, &[Operation::RepairGpt { disk: d }]);
        let Ok(Table::Gpt(gpt)) = &repaired.table else { panic!("expected GPT") };
        assert!(gpt.primary_ok && gpt.backup_ok, "after repairing sector {lba}");
    }
}

/// Fills the volume at `letter` with files of random data in a few folders, then deletes every other one, so the
/// files left are spread over the whole volume.
fn scatter_files(letter: char, count: u32, kib: u32) {
    powershell(&format!(
        r#"$r = New-Object Random 7
        foreach ($i in 1..{count}) {{
            $dir = '{letter}:\d' + ($i % 4) + '\sub'
            New-Item -ItemType Directory -Force $dir | Out-Null
            $b = New-Object byte[] ({kib} * 1024 + $i)
            $r.NextBytes($b)
            [IO.File]::WriteAllBytes($dir + '\f' + $i + '.bin', $b)
        }}
        foreach ($i in 1..{count}) {{
            if ($i % 2 -eq 0) {{ Remove-Item ('{letter}:\d' + ($i % 4) + '\sub\f' + $i + '.bin') }}
        }}"#
    ));
}

/// Every file under `root` by its path below it, with its SHA-256.
fn hashes(root: &str) -> Vec<(String, String)> {
    let out = powershell(&format!(
        "Get-ChildItem -LiteralPath '{root}' -Recurse -File | Get-FileHash | \
         ForEach-Object {{ $_.Path.Substring({}) + '|' + $_.Hash }}",
        root.len()
    ));
    let mut found: Vec<(String, String)> =
        out.lines().filter_map(|l| l.trim().split_once('|')).map(|(p, h)| (p.to_string(), h.to_string())).collect();
    found.sort();
    found
}

#[test]
#[ignore = "needs administrator rights and diskpart"]
fn fat32_and_exfat_shrink_and_grow_keeping_their_files() {
    let letters = free_letters();
    let (a, b) = (letters[letters.len() - 1], letters[letters.len() - 2]);
    let disk = TestDisk::create(
        "fat-resize",
        &format!(
            "convert gpt\n\
             create partition primary size=200\nformat quick fs=fat32 label=FATSIZE\nassign letter={a}\n\
             create partition primary size=150 offset=267264\nformat quick fs=exfat label=EXSIZE\nassign letter={b}"
        ),
    );
    let d = disk.index;
    scatter_files(a, 90, 2000);
    scatter_files(b, 70, 2000);
    let (fat_files, ex_files) = (hashes(&format!("{a}:\\")), hashes(&format!("{b}:\\")));
    assert_eq!(fat_files.len(), 45);
    let (fat, _) = labelled(d, "FATSIZE");
    let (ex, _) = labelled(d, "EXSIZE");

    run_ops(d, &[resize(d, fat, fat, 150 * MIB), resize(d, ex, ex, 80 * MIB)]);
    assert_eq!(hashes(&format!("{a}:\\")), fat_files, "FAT32 files after shrinking");
    assert_eq!(hashes(&format!("{b}:\\")), ex_files, "exFAT files after shrinking");

    // diskpart may put a Microsoft Reserved partition first, so the FAT32 partition grows up to the exFAT one.
    run_ops(d, &[resize(d, fat, fat, ex - fat), resize(d, ex, ex, 230 * MIB)]);
    assert_eq!(hashes(&format!("{a}:\\")), fat_files, "FAT32 files after growing");
    assert_eq!(hashes(&format!("{b}:\\")), ex_files, "exFAT files after growing");
    let grown = windows_view(d);
    assert!(grown.iter().any(|w| w.label == "FATSIZE" && w.total.is_some_and(|t| t > 230 * MIB)));
}

#[test]
#[ignore = "needs administrator rights and diskpart"]
fn a_partition_is_split_and_merged_back() {
    let letters = free_letters();
    let (a, b) = (letters[letters.len() - 1], letters[letters.len() - 2]);
    let disk = TestDisk::create(
        "split",
        &format!(
            "convert gpt\ncreate partition primary size=300\nformat quick fs=exfat label=WHOLE\nassign letter={a}"
        ),
    );
    let d = disk.index;
    scatter_files(a, 40, 1000);
    let files = hashes(&format!("{a}:\\"));
    let (offset, size) = labelled(d, "WHOLE");

    let split = Operation::Split {
        disk: d,
        offset,
        size: 180 * MIB,
        format: spec(FsChoice::Fat32, "SPLITOFF"),
        letter: Some(b),
    };
    run_ops(d, &[split]);
    assert_eq!(hashes(&format!("{a}:\\")), files, "files left in the first part");
    let (second, _) = labelled(d, "SPLITOFF");
    write_marker(b);

    let merge = Operation::Merge { disk: d, offset, other: second, folder: "From split".into() };
    let merged = run_ops(d, &[merge]);
    assert!(merged.partitions.iter().all(|p| p.offset != second), "the split-off partition is gone");
    assert_eq!(labelled(d, "WHOLE"), (offset, size), "the partition is whole again");
    assert_eq!(hashes(&format!("{a}:\\")).len(), files.len() + 1);
    let text = powershell(&format!(r"Get-Content -LiteralPath '{a}:\From split\pw-marker.txt'"));
    assert_eq!(text.trim(), MARKER);
}

#[test]
#[ignore = "needs administrator rights and diskpart"]
fn an_interrupted_resize_is_finished_later() {
    let letter = *free_letters().last().expect("a free drive letter");
    let disk = TestDisk::create(
        "resize-resume",
        &format!(
            "convert gpt\ncreate partition primary size=140\nformat quick fs=fat32 label=GROWME\nassign letter={letter}"
        ),
    );
    let d = disk.index;
    scatter_files(letter, 60, 2000);
    let files = hashes(&format!("{letter}:\\"));
    let (offset, _) = labelled(d, "GROWME");

    // Growing FAT32 this much needs a larger FAT, so the data area moves, which can be stopped half way.
    let cancel = AtomicBool::new(false);
    let stop_part_way = &mut |p: pw_ops::Progress| {
        if p.fraction > 0.0 && p.fraction < 1.0 {
            cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    };
    let stopped = execute(&[resize(d, offset, offset, 400 * MIB)], stop_part_way, &cancel);
    assert!(stopped.unwrap_err().contains("Stopped in the middle"));
    let found = interrupted_move().expect("the resize's journal");
    assert!(found.resumable && found.description.contains("resized"), "{}", found.description);
    assert!(scan(d).partitions.iter().all(|p| p.offset != offset), "the partition is out of the table meanwhile");

    resume_move(&mut |_| {}, &AtomicBool::new(false)).expect("the resize should finish");
    assert!(interrupted_move().is_none());
    thread::sleep(Duration::from_secs(2));
    assert_eq!(labelled(d, "GROWME"), (offset, 400 * MIB));
    assert_eq!(hashes(&format!("{letter}:\\")), files);
    let grown = scan(d).partitions.into_iter().find(|p| p.offset == offset).unwrap();
    let (clean, report) = check_volume(grown.volume.as_ref().expect("a mounted volume"), false).unwrap();
    assert!(clean, "chkdsk found problems:\n{report}");
    assert_matches_windows(d);
}

fn copy(from: (u32, u64), to: (u32, u64), size: u64, letter: Option<char>) -> Operation {
    Operation::Copy {
        from_disk: from.0,
        from_offset: from.1,
        disk: to.0,
        offset: to.1,
        size,
        logical: false,
        letter,
        every_sector: false,
    }
}

#[test]
#[ignore = "needs administrator rights and diskpart"]
fn partitions_are_copied_to_another_disk_keeping_their_files() {
    let letters = free_letters();
    let [a, b, c, x, y, z] = letters[letters.len() - 6..] else { panic!("six free drive letters") };
    let source = TestDisk::create(
        "copy-from",
        &format!(
            "convert gpt\n\
             create partition primary size=120\nformat quick fs=ntfs label=COPYNTFS\nassign letter={a}\n\
             create partition primary size=100\nformat quick fs=fat32 label=COPYFAT\nassign letter={b}\n\
             create partition primary size=80\nformat quick fs=exfat label=COPYEX\nassign letter={c}"
        ),
    );
    let target = TestDisk::create("copy-to", "convert gpt");
    let (s, t) = (source.index, target.index);
    scatter_files(a, 40, 1500);
    scatter_files(b, 50, 1500);
    scatter_files(c, 40, 1000);
    let files: Vec<_> = [a, b, c].iter().map(|l| hashes(&format!("{l}:\\"))).collect();
    let (ntfs, ntfs_size) = labelled(s, "COPYNTFS");
    let (fat, _) = labelled(s, "COPYFAT");
    let (ex, ex_size) = labelled(s, "COPYEX");

    let cancel = AtomicBool::new(false);
    let stop_part_way = &mut |p: pw_ops::Progress| {
        if p.fraction > 0.0 && p.fraction < 1.0 {
            cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    };
    // diskpart may have made a Microsoft Reserved partition, so the copies go after whatever is there.
    let before = scan(t).partitions.iter().map(|p| (p.offset, p.size)).collect::<Vec<_>>();
    let base = before.iter().map(|(o, s)| o + s).max().unwrap_or(0).next_multiple_of(MIB) + MIB;
    let stopped = execute(&[copy((s, ntfs), (t, base), ntfs_size, None)], stop_part_way, &cancel);
    assert!(stopped.unwrap_err().contains("not added to the disk"));
    let after = scan(t).partitions.iter().map(|p| (p.offset, p.size)).collect::<Vec<_>>();
    assert_eq!(after, before, "a copy cut short leaves nothing in the table");

    // The NTFS copy keeps its size; the FAT32 one grows by half, which needs a larger FAT.
    run_ops_on(
        &[s, t],
        &[
            copy((s, ntfs), (t, base), ntfs_size, Some(x)),
            copy((s, fat), (t, base + 125 * MIB), 150 * MIB, Some(y)),
            copy((s, ex), (t, base + 280 * MIB), ex_size + 20 * MIB, Some(z)),
        ],
    );
    for (letter, files) in [x, y, z].iter().zip(&files) {
        assert_eq!(&hashes(&format!("{letter}:\\")), files, "files on the copy at {letter}:");
    }
    let view = windows_view(t);
    assert!(view.iter().any(|w| w.label == "COPYFAT" && w.total.is_some_and(|t| t > 140 * MIB)));

    let smaller = copy((s, ntfs), (t, base + 385 * MIB), 10 * MIB, None);
    assert!(simulate(&[scan(s), scan(t)], &[smaller]).unwrap_err().contains("needs"), "a copy cannot be smaller");
}

#[test]
#[ignore = "needs administrator rights and diskpart"]
fn a_disk_is_copied_filling_the_other_disk() {
    let letters = free_letters();
    let [a, b, x, y] = letters[letters.len() - 4..] else { panic!("four free drive letters") };
    let source = TestDisk::create(
        "copydisk-from",
        &format!(
            "convert mbr\n\
             create partition primary size=100\nformat quick fs=fat32 label=DISKFAT\nassign letter={a}\nactive\n\
             create partition extended size=200\n\
             create partition logical size=150\nformat quick fs=ntfs label=DISKNTFS\nassign letter={b}"
        ),
    );
    let target = TestDisk::create("copydisk-to", "convert gpt");
    let (s, t) = (source.index, target.index);
    scatter_files(a, 40, 1000);
    scatter_files(b, 40, 1500);
    let files = [hashes(&format!("{a}:\\")), hashes(&format!("{b}:\\"))];

    let copy_disk = Operation::CopyDisk { from_disk: s, disk: t, fit: true, every_sector: false };
    let copied = run_ops_on(&[s, t], &[copy_disk]).remove(1);
    assert_eq!(style(t), "MBR");
    assert_eq!(copied.partitions.len(), 2);
    let end = copied.partitions.iter().map(|p| p.offset + p.size).max().unwrap();
    assert!(end > copied.info.size - 2 * MIB, "the partitions fill the disk");
    assert_eq!(windows_partition(t, copied.partitions[0].offset, "IsActive"), "True");

    let (fat, _) = labelled(t, "DISKFAT");
    let (ntfs, _) = labelled(t, "DISKNTFS");
    run_ops(
        t,
        &[
            Operation::SetLetter { disk: t, offset: fat, letter: Some(x) },
            Operation::SetLetter { disk: t, offset: ntfs, letter: Some(y) },
        ],
    );
    assert_eq!(hashes(&format!("{x}:\\")), files[0]);
    assert_eq!(hashes(&format!("{y}:\\")), files[1]);
}

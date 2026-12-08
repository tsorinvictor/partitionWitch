//! Builds throwaway VHDX disks with Windows' own tools and checks that Partition Witch reads them the
//! way Windows does. Needs an elevated shell: `cargo test -p pw-win -- --ignored`.

use std::{env, fs, path::PathBuf, process::Command, thread, time::Duration};

use pw_fs::FsKind;
use pw_win::{disk_info, scan_disk, volumes};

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
            "create vdisk file=\"{p}\" maximum={DISK_MB} type=expandable\nselect vdisk file=\"{p}\"\nattach vdisk\n{layout}\n"
        ));
        let number = powershell(&format!("(Get-DiskImage -ImagePath '{p}' | Get-Disk).Number"));
        disk.index = number.trim().parse().expect("attached VHDX has no disk number");
        thread::sleep(Duration::from_secs(3));
        disk
    }
}

impl Drop for TestDisk {
    fn drop(&mut self) {
        let p = self.path.display();
        diskpart(&format!("select vdisk file=\"{p}\"\ndetach vdisk noerr\n"));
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
        "Get-Partition -DiskNumber {index} | Where-Object Type -ne 'Extended' | ForEach-Object {{ \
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

fn assert_matches_windows(disk: &TestDisk) {
    let ours = scan_disk(disk_info(disk.index).unwrap(), &volumes());
    ours.table.as_ref().expect("partition table should be readable");
    let theirs = windows_view(disk.index);
    assert_eq!(ours.partitions.len(), theirs.len(), "partition count");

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
    assert_matches_windows(&disk);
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
    assert_matches_windows(&disk);
}

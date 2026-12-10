use std::{
    fs::File,
    io,
    process::Command,
    thread,
    time::{Duration, Instant},
};

use windows_sys::Win32::{
    Storage::FileSystem::{
        DeleteVolumeMountPointW, GetLogicalDrives, GetVolumeNameForVolumeMountPointW, GetVolumePathNameW,
        SetVolumeLabelW, SetVolumeMountPointW,
    },
    System::{
        Ioctl::{
            FSCTL_DISMOUNT_VOLUME, FSCTL_LOCK_VOLUME, IOCTL_DISK_GET_PARTITION_INFO_EX, IOCTL_DISK_UPDATE_PROPERTIES,
            PARTITION_INFORMATION_EX,
        },
        SystemInformation::GetSystemWindowsDirectoryW,
    },
};

use pw_core::{human_size, u64_at};

use crate::{
    device::{Access, WinDisk, ioctl, open},
    scan::volume_at,
    volumes::{Volume, from_wide, volumes, wide},
};

const VOLUME_WAIT: Duration = Duration::from_secs(20);
const LOCK_WAIT: Duration = Duration::from_secs(5);

fn check(ok: i32) -> io::Result<()> {
    if ok == 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

/// Makes Windows re-read the partition table after it was written.
pub fn update_properties(disk: &WinDisk) -> io::Result<()> {
    ioctl(disk.file(), IOCTL_DISK_UPDATE_PROPERTIES, &[], 0).map(drop)
}

/// Exclusive access to a partition: while held, nothing else can use it and its sectors may be written through
/// the disk handle. Dropping it lets Windows mount the partition again.
pub struct VolumeLock {
    _file: File,
}

/// Locks every partition on the disk that overlaps `len` bytes from `offset`. Windows refuses raw writes into
/// any partition it has mounted, including hidden ones that have no volume name, so partitions are found
/// through their device names rather than through the volume list.
pub fn lock_range(disk: u32, offset: u64, len: u64) -> io::Result<Vec<VolumeLock>> {
    let mut locks = Vec::new();
    for n in 1..=128 {
        let Ok(file) = open(&format!(r"\\.\Harddisk{disk}Partition{n}"), Access::ReadWrite) else { continue };
        let info = ioctl(&file, IOCTL_DISK_GET_PARTITION_INFO_EX, &[], size_of::<PARTITION_INFORMATION_EX>())?;
        let (start, size) = (u64_at(&info, 8), u64_at(&info, 16));
        if start >= offset + len || offset >= start + size {
            continue;
        }
        lock_volume(&file).map_err(|e| {
            io::Error::new(
                e.kind(),
                format!(
                    "The partition at {} on disk {disk} is in use. Close the programs and windows using it, then try again.",
                    human_size(start)
                ),
            )
        })?;
        ioctl(&file, FSCTL_DISMOUNT_VOLUME, &[], 0)?;
        locks.push(VolumeLock { _file: file });
    }
    Ok(locks)
}

/// Locks every volume with a part on the disk, through its volume name. Dynamic volumes need this: they are not
/// partitions, so `lock_range` cannot find them.
pub fn lock_volumes(disk: u32) -> io::Result<Vec<VolumeLock>> {
    let mut locks = Vec::new();
    for v in volumes().iter().filter(|v| v.extents.iter().any(|x| x.disk == disk)) {
        let file = open(v.guid_path.trim_end_matches('\\'), Access::ReadWrite)?;
        lock_volume(&file).map_err(|e| {
            let name = v.letter().unwrap_or(&v.guid_path);
            io::Error::new(
                e.kind(),
                format!("The volume {name} is in use. Close the programs and windows using it, then try again."),
            )
        })?;
        ioctl(&file, FSCTL_DISMOUNT_VOLUME, &[], 0)?;
        locks.push(VolumeLock { _file: file });
    }
    Ok(locks)
}

/// Locks a volume, retrying for a moment: right after a table changes, Windows' own services often have a newly
/// mounted volume open briefly.
fn lock_volume(file: &File) -> io::Result<()> {
    let start = Instant::now();
    loop {
        match ioctl(file, FSCTL_LOCK_VOLUME, &[], 0) {
            Ok(_) => return Ok(()),
            Err(_) if start.elapsed() < LOCK_WAIT => thread::sleep(Duration::from_millis(250)),
            Err(e) => return Err(e),
        }
    }
}

pub fn set_label(volume: &Volume, label: &str) -> io::Result<()> {
    let (root, label) = (wide(&volume.guid_path), wide(label));
    // SAFETY: both strings are NUL-terminated and outlive the call.
    check(unsafe { SetVolumeLabelW(root.as_ptr(), label.as_ptr()) })
}

/// Replaces the volume's drive letter with `letter`, or just removes it.
pub fn set_letter(volume: &Volume, letter: Option<char>) -> io::Result<()> {
    for current in volume.mount_points.iter().filter(|m| m.len() == 3 && m.ends_with(":\\")) {
        let path = wide(current);
        // SAFETY: `path` is NUL-terminated and outlives the call.
        check(unsafe { DeleteVolumeMountPointW(path.as_ptr()) })?;
    }
    let Some(letter) = letter else { return Ok(()) };
    let (mount, target) = (wide(&format!("{letter}:\\")), wide(&volume.guid_path));
    // SAFETY: both strings are NUL-terminated and outlive the call.
    check(unsafe { SetVolumeMountPointW(mount.as_ptr(), target.as_ptr()) })
}

/// Drive letters C to Z that nothing on the system uses, including network and optical drives.
pub fn free_letters() -> Vec<char> {
    // SAFETY: no arguments; returns a bit mask.
    let used = unsafe { GetLogicalDrives() };
    ('C'..='Z').filter(|c| used & (1 << (*c as u32 - 'A' as u32)) == 0).collect()
}

/// The `\\?\Volume{GUID}\` path of the volume holding the Windows directory.
pub fn system_volume() -> Option<String> {
    let mut windir = [0u16; 260];
    let mut root = [0u16; 260];
    let mut name = [0u16; 64];
    // SAFETY: each buffer's length is passed with it; inputs are NUL-terminated by the previous call.
    unsafe {
        if GetSystemWindowsDirectoryW(windir.as_mut_ptr(), windir.len() as u32) == 0
            || GetVolumePathNameW(windir.as_ptr(), root.as_mut_ptr(), root.len() as u32) == 0
            || GetVolumeNameForVolumeMountPointW(root.as_ptr(), name.as_mut_ptr(), name.len() as u32) == 0
        {
            return None;
        }
    }
    Some(from_wide(&name))
}

/// Polls until Windows has created a volume for the partition at `offset`, e.g. after a new table was written.
pub fn wait_for_volume(disk: u32, offset: u64) -> Option<Volume> {
    let start = Instant::now();
    loop {
        if let Some(v) = volume_at(&volumes(), disk, offset) {
            return Some(v);
        }
        if start.elapsed() > VOLUME_WAIT {
            return None;
        }
        thread::sleep(Duration::from_millis(250));
    }
}

fn run(program: &str, args: &[&str]) -> io::Result<(bool, String)> {
    let out = Command::new(program).args(args).output()?;
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    Ok((out.status.success(), text))
}

pub(crate) fn powershell(command: &str) -> io::Result<String> {
    let (ok, output) = run("powershell", &["-NoProfile", "-NonInteractive", "-Command", command])?;
    if ok { Ok(output) } else { Err(io::Error::other(output.trim().to_string())) }
}

/// Makes the Windows installed on the volume mounted at `root`, such as `W:\`, give the drive letters and volume
/// names it gave the volume `old` to the volume `new` instead. Both are identities as its MountedDevices registry
/// key records them. Returns how many entries changed.
pub fn retarget_mounted_devices(root: &str, old: &[u8], new: &[u8]) -> io::Result<usize> {
    let bytes = |b: &[u8]| b.iter().map(u8::to_string).collect::<Vec<_>>().join(",");
    let (old, new) = (bytes(old), bytes(new));
    let hive = format!("{root}Windows\\System32\\config\\SYSTEM").replace('\'', "''");
    let script = format!(
        "$ErrorActionPreference = 'Stop'
        & reg.exe load HKLM\\PW_MIGRATE '{hive}' | Out-Null
        if ($LASTEXITCODE -ne 0) {{ throw 'The registry of the copied Windows cannot be loaded.' }}
        try {{
            $k = [Microsoft.Win32.Registry]::LocalMachine.OpenSubKey('PW_MIGRATE\\MountedDevices', $true)
            if (-not $k) {{ throw 'The copied Windows has no MountedDevices registry key.' }}
            $n = 0
            foreach ($name in $k.GetValueNames()) {{
                $v = $k.GetValue($name)
                if ($v -is [byte[]] -and ($v -join ',') -eq '{old}') {{
                    $k.SetValue($name, [byte[]]({new}), 'Binary')
                    $n++
                }}
            }}
            $k.Close()
            $n
        }} finally {{
            [GC]::Collect()
            [GC]::WaitForPendingFinalizers()
            & reg.exe unload HKLM\\PW_MIGRATE | Out-Null
            if ($LASTEXITCODE -ne 0) {{ throw 'The registry of the copied Windows could not be closed.' }}
        }}"
    );
    let output = powershell(&script)?;
    output
        .lines()
        .rev()
        .find_map(|l| l.trim().parse().ok())
        .ok_or_else(|| io::Error::other(format!("Unexpected answer from the registry edit: {}", output.trim())))
}

/// Makes the disk holding the system partition mounted at `system` start the Windows in `windows`, such as
/// `W:\Windows`, with Windows' own `bcdboot`. Given the system partition, bcdboot leaves the PC's firmware boot
/// entries alone.
pub fn make_bootable(windows: &str, system: char, uefi: bool) -> io::Result<()> {
    let target = format!("{system}:");
    let (ok, output) = run("bcdboot", &[windows, "/s", &target, "/f", if uefi { "UEFI" } else { "BIOS" }])?;
    if ok { Ok(()) } else { Err(io::Error::other(format!("bcdboot failed: {}", output.trim()))) }
}

/// Formats with Windows' own NTFS formatter.
pub fn format_ntfs(volume: &Volume, label: &str, cluster_size: Option<u32>) -> io::Result<()> {
    let quote = |s: &str| format!("'{}'", s.replace('\'', "''"));
    let mut command = format!(
        "Format-Volume -Path {} -FileSystem NTFS -NewFileSystemLabel {} -Force -Confirm:$false -ErrorAction Stop",
        quote(&volume.guid_path),
        quote(label)
    );
    if let Some(c) = cluster_size {
        command.push_str(&format!(" -AllocationUnitSize {c}"));
    }
    let (ok, output) =
        run("powershell", &["-NoProfile", "-NonInteractive", "-Command", &format!("{command} | Out-Null")])?;
    if ok { Ok(()) } else { Err(io::Error::other(format!("NTFS format failed: {}", output.trim()))) }
}

/// Resizes the partition at `offset` and its NTFS file system with Windows' own tools, which move files out of the
/// way when shrinking.
pub fn resize_partition(disk: u32, offset: u64, size: u64) -> io::Result<()> {
    let command = format!(
        "$p = Get-Partition -DiskNumber {disk} | Where-Object Offset -eq {offset}; \
         if (-not $p) {{ throw 'The partition is gone.' }}; \
         $p | Resize-Partition -Size {size} -ErrorAction Stop"
    );
    let (ok, output) = run("powershell", &["-NoProfile", "-NonInteractive", "-Command", &command])?;
    if ok {
        Ok(())
    } else {
        Err(io::Error::other(format!("Windows could not resize the partition: {}", output.trim())))
    }
}

/// Runs Windows' `chkdsk` on the volume. Returns whether it found the volume clean, and its report.
pub fn check_volume(volume: &Volume, fix: bool) -> io::Result<(bool, String)> {
    let path = volume.guid_path.trim_end_matches('\\');
    let args: &[&str] = if fix { &[path, "/f", "/x"] } else { &[path] };
    run("chkdsk", args)
}

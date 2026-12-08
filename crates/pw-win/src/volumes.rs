use std::io;

use pw_core::{u32_at, u64_at};
use windows_sys::Win32::{
    Foundation::INVALID_HANDLE_VALUE,
    Storage::FileSystem::{
        FindFirstVolumeW, FindNextVolumeW, FindVolumeClose, GetVolumePathNamesForVolumeNameW,
        IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS,
    },
};

use crate::device::{Access, ioctl, open};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Extent {
    pub disk: u32,
    pub offset: u64,
    pub size: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Volume {
    /// `\\?\Volume{GUID}\`: works as a directory path even when the volume has no drive letter.
    pub guid_path: String,
    /// Drive letters (`C:\`) and folder mount points.
    pub mount_points: Vec<String>,
    pub extents: Vec<Extent>,
}

impl Volume {
    pub fn letter(&self) -> Option<&str> {
        self.mount_points.iter().map(String::as_str).find(|m| m.len() == 3 && m.ends_with(":\\"))
    }
}

pub(crate) fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

pub(crate) fn from_wide(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

fn mount_points(guid_path: &str) -> Vec<String> {
    let name = wide(guid_path);
    let mut buf = vec![0u16; 1024];
    let mut needed = 0u32;
    // SAFETY: `name` is NUL-terminated and `buf`'s length is passed with it.
    let ok =
        unsafe { GetVolumePathNamesForVolumeNameW(name.as_ptr(), buf.as_mut_ptr(), buf.len() as u32, &mut needed) };
    if ok == 0 {
        return Vec::new();
    }
    buf.split(|&c| c == 0).filter(|s| !s.is_empty()).map(String::from_utf16_lossy).collect()
}

fn extents(guid_path: &str) -> io::Result<Vec<Extent>> {
    let device = open(guid_path.trim_end_matches('\\'), Access::Query)?;
    let reply = ioctl(&device, IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS, &[], 8 + 24 * 32)?;
    let count = u32_at(&reply, 0) as usize;
    Ok((0..count)
        .map(|i| 8 + i * 24)
        .take_while(|&at| at + 24 <= reply.len())
        .map(|at| Extent { disk: u32_at(&reply, at), offset: u64_at(&reply, at + 8), size: u64_at(&reply, at + 16) })
        .collect())
}

pub fn volumes() -> Vec<Volume> {
    let mut found = Vec::new();
    let mut buf = [0u16; 260];
    // SAFETY: `buf`'s length is passed with it; the handle is closed below.
    let handle = unsafe { FindFirstVolumeW(buf.as_mut_ptr(), buf.len() as u32) };
    if handle == INVALID_HANDLE_VALUE {
        return found;
    }
    loop {
        let guid_path = from_wide(&buf);
        found.push(Volume {
            mount_points: mount_points(&guid_path),
            extents: extents(&guid_path).unwrap_or_default(),
            guid_path,
        });
        // SAFETY: `handle` came from FindFirstVolumeW and is still open.
        if unsafe { FindNextVolumeW(handle, buf.as_mut_ptr(), buf.len() as u32) } == 0 {
            break;
        }
    }
    // SAFETY: as above; closed exactly once.
    unsafe { FindVolumeClose(handle) };
    found
}

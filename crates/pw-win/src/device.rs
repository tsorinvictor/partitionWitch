use std::{
    fs::{File, OpenOptions},
    io,
    os::windows::{
        fs::{FileExt, OpenOptionsExt},
        io::AsRawHandle,
    },
    ptr,
};

use pw_core::{BlockDevice, u32_at, u64_at};
use windows_sys::Win32::{
    Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE},
    System::{
        IO::DeviceIoControl,
        Ioctl::{
            FSCTL_ALLOW_EXTENDED_DASD_IO, IOCTL_DISK_GET_DRIVE_GEOMETRY_EX, IOCTL_DISK_GET_LENGTH_INFO,
            IOCTL_STORAGE_QUERY_PROPERTY,
        },
    },
};

const MAX_DISKS: u32 = 64;
const STORAGE_DEVICE_PROPERTY: u32 = 0;
const STORAGE_ACCESS_ALIGNMENT_PROPERTY: u32 = 6;
const STORAGE_SEEK_PENALTY_PROPERTY: u32 = 7;

pub(crate) enum Access {
    Query,
    Read,
    ReadWrite,
}

pub(crate) fn open(path: &str, access: Access) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE);
    match access {
        Access::Query => options.access_mode(0),
        Access::Read => options.read(true),
        Access::ReadWrite => options.read(true).write(true),
    };
    options.open(path)
}

pub(crate) fn drive_path(index: u32) -> String {
    format!(r"\\.\PhysicalDrive{index}")
}

pub(crate) fn ioctl(file: &File, code: u32, input: &[u8], output_len: usize) -> io::Result<Vec<u8>> {
    let mut output = vec![0u8; output_len];
    let mut returned = 0u32;
    // SAFETY: both buffers outlive the synchronous call and their lengths are passed alongside them.
    let ok = unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            code,
            input.as_ptr().cast(),
            input.len() as u32,
            output.as_mut_ptr().cast(),
            output.len() as u32,
            &mut returned,
            ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    output.truncate(returned as usize);
    Ok(output)
}

pub(crate) fn query_property(file: &File, property: u32, output_len: usize) -> io::Result<Vec<u8>> {
    let mut query = [0u8; 12];
    query[..4].copy_from_slice(&property.to_le_bytes());
    ioctl(file, IOCTL_STORAGE_QUERY_PROPERTY, &query, output_len)
}

fn geometry(file: &File) -> io::Result<(u64, u32)> {
    let geo = ioctl(file, IOCTL_DISK_GET_DRIVE_GEOMETRY_EX, &[], 256)?;
    if geo.len() < 32 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "short geometry reply"));
    }
    Ok((u64_at(&geo, 24), u32_at(&geo, 20)))
}

#[derive(Clone, Debug)]
pub struct DiskInfo {
    pub index: u32,
    pub vendor: String,
    pub model: String,
    pub serial: String,
    pub firmware: String,
    pub bus: &'static str,
    pub removable: bool,
    pub ssd: Option<bool>,
    pub size: u64,
    pub sector_size: u32,
    pub physical_sector_size: Option<u32>,
}

impl DiskInfo {
    pub fn is_nvme(&self) -> bool {
        self.bus == "NVMe"
    }
}

fn bus_name(code: u32) -> &'static str {
    match code {
        0x01 => "SCSI",
        0x02 => "ATAPI",
        0x03 => "ATA",
        0x04 => "IEEE 1394",
        0x06 => "Fibre Channel",
        0x07 => "USB",
        0x08 => "RAID",
        0x09 => "iSCSI",
        0x0A => "SAS",
        0x0B => "SATA",
        0x0C => "SD",
        0x0D => "MMC",
        0x0E | 0x0F => "Virtual",
        0x10 => "Storage Spaces",
        0x11 => "NVMe",
        0x12 => "SCM",
        0x13 => "UFS",
        _ => "Unknown",
    }
}

fn descriptor_string(desc: &[u8], offset_at: usize) -> String {
    let offset = u32_at(desc, offset_at) as usize;
    if offset == 0 || offset >= desc.len() {
        return String::new();
    }
    let bytes = &desc[offset..];
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).trim().to_string()
}

pub fn disk_info(index: u32) -> io::Result<DiskInfo> {
    let file = open(&drive_path(index), Access::Query)?;
    let (size, sector_size) = geometry(&file)?;
    let desc = query_property(&file, STORAGE_DEVICE_PROPERTY, 1024)?;
    if desc.len() < 36 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "short device descriptor"));
    }
    let ssd = query_property(&file, STORAGE_SEEK_PENALTY_PROPERTY, 12).ok().filter(|d| d.len() >= 9).map(|d| d[8] == 0);
    let physical_sector_size = query_property(&file, STORAGE_ACCESS_ALIGNMENT_PROPERTY, 28)
        .ok()
        .filter(|d| d.len() >= 24)
        .map(|d| u32_at(&d, 20));

    Ok(DiskInfo {
        index,
        vendor: descriptor_string(&desc, 12),
        model: descriptor_string(&desc, 16),
        firmware: descriptor_string(&desc, 20),
        serial: descriptor_string(&desc, 24),
        bus: bus_name(u32_at(&desc, 28)),
        removable: desc[10] != 0,
        ssd,
        size,
        sector_size,
        physical_sector_size,
    })
}

pub fn disk_indices() -> Vec<u32> {
    (0..MAX_DISKS).filter(|&i| open(&drive_path(i), Access::Query).is_ok()).collect()
}

/// A physical disk. Reads and writes may start and end anywhere; they are widened to whole sectors.
pub struct WinDisk {
    file: File,
    size: u64,
    sector_size: u32,
}

impl WinDisk {
    pub fn open(index: u32) -> io::Result<Self> {
        Self::open_with(index, Access::Read)
    }

    /// Windows still refuses writes inside a mounted volume unless that volume is locked first.
    pub fn open_writable(index: u32) -> io::Result<Self> {
        Self::open_with(index, Access::ReadWrite)
    }

    fn open_with(index: u32, access: Access) -> io::Result<Self> {
        let file = open(&drive_path(index), access)?;
        let (size, sector_size) = geometry(&file)?;
        Ok(Self { file, size, sector_size })
    }

    /// A volume or snapshot device, such as `\\?\GLOBALROOT\Device\HarddiskVolumeShadowCopy1`, read only. Its
    /// sectors are those of the disk its volume lies on, of `sector_size` bytes.
    pub(crate) fn open_device(path: &str, sector_size: u32) -> io::Result<Self> {
        let file = open(path, Access::Read)?;
        // Once mounted, reads past the file system's end (NTFS's backup boot sector) fail without this.
        ioctl(&file, FSCTL_ALLOW_EXTENDED_DASD_IO, &[], 0).ok();
        let size = u64_at(&ioctl(&file, IOCTL_DISK_GET_LENGTH_INFO, &[], 8)?, 0);
        Ok(Self { file, size, sector_size })
    }

    pub(crate) fn file(&self) -> &File {
        &self.file
    }

    fn sector_span(&self, offset: u64, len: usize) -> io::Result<(u64, u64)> {
        let ss = self.sector_size as u64;
        let end = offset + len as u64;
        if end > self.size {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "access past end of disk"));
        }
        Ok((offset / ss * ss, end.div_ceil(ss) * ss))
    }

    fn read_sectors(&self, start: u64, buf: &mut [u8]) -> io::Result<()> {
        let mut done = 0;
        while done < buf.len() {
            match self.file.seek_read(&mut buf[done..], start + done as u64)? {
                0 => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "disk returned no data")),
                n => done += n,
            }
        }
        Ok(())
    }
}

impl BlockDevice for WinDisk {
    fn size(&self) -> u64 {
        self.size
    }

    fn sector_size(&self) -> u32 {
        self.sector_size
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let (start, end) = self.sector_span(offset, buf.len())?;
        let mut sectors = vec![0u8; (end - start) as usize];
        self.read_sectors(start, &mut sectors)?;
        let skip = (offset - start) as usize;
        buf.copy_from_slice(&sectors[skip..skip + buf.len()]);
        Ok(())
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<()> {
        let (start, end) = self.sector_span(offset, buf.len())?;
        let aligned = start == offset && end == offset + buf.len() as u64;
        let mut sectors;
        let data = if aligned {
            buf
        } else {
            sectors = vec![0u8; (end - start) as usize];
            self.read_sectors(start, &mut sectors)?;
            let skip = (offset - start) as usize;
            sectors[skip..skip + buf.len()].copy_from_slice(buf);
            &sectors[..]
        };
        let mut done = 0;
        while done < data.len() {
            match self.file.seek_write(&data[done..], start + done as u64)? {
                0 => return Err(io::Error::new(io::ErrorKind::WriteZero, "disk accepted no data")),
                n => done += n,
            }
        }
        Ok(())
    }

    fn flush(&self) -> io::Result<()> {
        self.file.sync_all()
    }
}

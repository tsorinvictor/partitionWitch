use std::io;

use crate::{device::WinDisk, manage::powershell, volumes::Volume};

/// A Volume Shadow Copy snapshot of one volume, deleted again when dropped.
pub struct Snapshot {
    id: String,
    device: String,
}

impl Snapshot {
    /// Takes a snapshot of `volume` through WMI. Windows keeps what the snapshot needs in the volume's shadow
    /// storage, on the volume itself unless configured otherwise, until the snapshot is deleted.
    pub fn create(volume: &Volume) -> io::Result<Self> {
        let path = volume.guid_path.replace('\'', "''");
        let script = format!(
            "$ErrorActionPreference = 'Stop'
            $r = Invoke-CimMethod -ClassName Win32_ShadowCopy -MethodName Create `
                -Arguments @{{ Volume = '{path}'; Context = 'ClientAccessible' }}
            if ($r.ReturnValue -ne 0) {{ throw ('The Volume Shadow Copy service refused, with error ' + $r.ReturnValue + '.') }}
            $s = Get-CimInstance Win32_ShadowCopy -Filter ('ID=''' + $r.ShadowID + '''')
            $r.ShadowID + '|' + $s.DeviceObject"
        );
        let output = powershell(&script)
            .map_err(|e| io::Error::other(format!("Windows could not take a snapshot of the volume: {e}")))?;
        let line = output.lines().rev().find(|l| l.contains('|')).unwrap_or_default().trim();
        match line.split_once('|') {
            Some((id, device)) if id.starts_with('{') && device.starts_with(r"\\?\GLOBALROOT") => {
                Ok(Self { id: id.to_string(), device: device.to_string() })
            }
            _ => Err(io::Error::other(format!(
                "Unexpected answer from the Volume Shadow Copy service: {}",
                output.trim()
            ))),
        }
    }

    /// The snapshot as a read-only device, its first byte the volume's first, with sectors of `sector_size` bytes.
    pub fn open(&self, sector_size: u32) -> io::Result<WinDisk> {
        WinDisk::open_device(&self.device, sector_size)
    }
}

impl Drop for Snapshot {
    fn drop(&mut self) {
        let script = format!("Get-CimInstance Win32_ShadowCopy -Filter 'ID=''{}''' | Remove-CimInstance", self.id);
        powershell(&script).ok();
    }
}

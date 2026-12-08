use std::io;

use pw_core::{u16_at, u32_at};
use windows_sys::Win32::System::Ioctl::{IOCTL_STORAGE_QUERY_PROPERTY, SMART_RCV_DRIVE_DATA};

use crate::device::{Access, drive_path, ioctl, open};

const STORAGE_DEVICE_PROTOCOL_SPECIFIC_PROPERTY: u32 = 50;
const PROTOCOL_TYPE_NVME: u32 = 3;
const NVME_DATA_TYPE_LOG_PAGE: u32 = 2;
const NVME_LOG_HEALTH: u32 = 2;
const PROTOCOL_DATA_HEADER: usize = 40;
const LOG_SIZE: usize = 512;

const SMART_READ_ATTRIBUTES: u8 = 0xD0;
const SMART_READ_THRESHOLDS: u8 = 0xD1;
const SMART_COMMAND: u8 = 0xB0;
const SMART_ENTRIES: usize = 30;

#[derive(Clone, Debug)]
pub struct SmartAttribute {
    pub id: u8,
    pub name: &'static str,
    pub current: u8,
    pub worst: u8,
    pub threshold: u8,
    pub raw: u64,
}

impl SmartAttribute {
    pub fn failing(&self) -> bool {
        self.threshold != 0 && self.current <= self.threshold
    }
}

#[derive(Clone, Debug)]
pub struct NvmeHealth {
    pub critical_warning: u8,
    pub temperature_c: i32,
    pub available_spare: u8,
    pub spare_threshold: u8,
    pub percentage_used: u8,
    pub bytes_read: u128,
    pub bytes_written: u128,
    pub power_cycles: u128,
    pub power_on_hours: u128,
    pub unsafe_shutdowns: u128,
    pub media_errors: u128,
    pub error_log_entries: u128,
}

#[derive(Clone, Debug)]
pub enum Health {
    Ata(Vec<SmartAttribute>),
    Nvme(NvmeHealth),
}

impl Health {
    pub fn ok(&self) -> bool {
        match self {
            Self::Ata(attrs) => !attrs.iter().any(SmartAttribute::failing),
            Self::Nvme(h) => h.critical_warning == 0 && h.available_spare >= h.spare_threshold,
        }
    }
}

pub fn read_health(index: u32, nvme: bool) -> io::Result<Health> {
    let file = open(&drive_path(index), Access::ReadWrite)?;
    if nvme {
        return nvme_health(&file).map(Health::Nvme);
    }
    let values = smart_command(&file, index, SMART_READ_ATTRIBUTES)?;
    let thresholds = smart_command(&file, index, SMART_READ_THRESHOLDS)?;
    Ok(Health::Ata(parse_ata(&values, &thresholds)))
}

fn nvme_health(file: &std::fs::File) -> io::Result<NvmeHealth> {
    let total = 8 + PROTOCOL_DATA_HEADER + LOG_SIZE;
    let mut request = vec![0u8; total];
    let fields = [
        STORAGE_DEVICE_PROTOCOL_SPECIFIC_PROPERTY,
        0,
        PROTOCOL_TYPE_NVME,
        NVME_DATA_TYPE_LOG_PAGE,
        NVME_LOG_HEALTH,
        0,
        PROTOCOL_DATA_HEADER as u32,
        LOG_SIZE as u32,
    ];
    for (i, v) in fields.iter().enumerate() {
        request[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
    }
    let reply = ioctl(file, IOCTL_STORAGE_QUERY_PROPERTY, &request, total)?;
    let log_at = 8 + u32_at(&reply, 8 + 16) as usize;
    let log = reply
        .get(log_at..log_at + LOG_SIZE)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "short NVMe health log"))?;
    Ok(parse_nvme(log))
}

fn u128_at(b: &[u8], at: usize) -> u128 {
    u128::from_le_bytes(b[at..at + 16].try_into().unwrap())
}

fn parse_nvme(log: &[u8]) -> NvmeHealth {
    let data_unit = 512 * 1000;
    NvmeHealth {
        critical_warning: log[0],
        temperature_c: u16_at(log, 1) as i32 - 273,
        available_spare: log[3],
        spare_threshold: log[4],
        percentage_used: log[5],
        bytes_read: u128_at(log, 32).saturating_mul(data_unit),
        bytes_written: u128_at(log, 48).saturating_mul(data_unit),
        power_cycles: u128_at(log, 112),
        power_on_hours: u128_at(log, 128),
        unsafe_shutdowns: u128_at(log, 144),
        media_errors: u128_at(log, 160),
        error_log_entries: u128_at(log, 176),
    }
}

fn smart_command(file: &std::fs::File, index: u32, feature: u8) -> io::Result<Vec<u8>> {
    let mut input = [0u8; 32];
    input[..4].copy_from_slice(&512u32.to_le_bytes());
    let drive_head = 0xA0 | (((index & 1) as u8) << 4);
    input[4..12].copy_from_slice(&[feature, 1, 1, 0x4F, 0xC2, drive_head, SMART_COMMAND, 0]);
    input[12] = index as u8;
    let reply = ioctl(file, SMART_RCV_DRIVE_DATA, &input, 16 + 512)?;
    reply
        .get(16..16 + 512)
        .map(<[u8]>::to_vec)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "short SMART reply"))
}

fn parse_ata(values: &[u8], thresholds: &[u8]) -> Vec<SmartAttribute> {
    let threshold_of = |id: u8| {
        (0..SMART_ENTRIES).map(|i| &thresholds[2 + i * 12..2 + i * 12 + 12]).find(|t| t[0] == id).map_or(0, |t| t[1])
    };
    (0..SMART_ENTRIES)
        .map(|i| &values[2 + i * 12..2 + i * 12 + 12])
        .filter(|e| e[0] != 0)
        .map(|e| {
            let mut raw = [0u8; 8];
            raw[..6].copy_from_slice(&e[5..11]);
            SmartAttribute {
                id: e[0],
                name: attribute_name(e[0]),
                current: e[3],
                worst: e[4],
                threshold: threshold_of(e[0]),
                raw: u64::from_le_bytes(raw),
            }
        })
        .collect()
}

fn attribute_name(id: u8) -> &'static str {
    match id {
        1 => "Read Error Rate",
        3 => "Spin-Up Time",
        4 => "Start/Stop Count",
        5 => "Reallocated Sectors",
        7 => "Seek Error Rate",
        9 => "Power-On Hours",
        10 => "Spin Retry Count",
        12 => "Power Cycle Count",
        170 => "Available Reserved Space",
        171 | 181 => "Program Fail Count",
        172 | 182 => "Erase Fail Count",
        173 => "Wear Leveling Count",
        174 => "Unexpected Power Loss",
        177 => "Wear Range Delta",
        180 => "Unused Reserved Blocks",
        183 => "Runtime Bad Blocks",
        184 => "End-to-End Errors",
        187 => "Reported Uncorrectable Errors",
        188 => "Command Timeouts",
        189 => "High Fly Writes",
        190 => "Airflow Temperature",
        192 => "Power-Off Retract Count",
        193 => "Load Cycle Count",
        194 => "Temperature",
        195 => "Hardware ECC Recovered",
        196 => "Reallocation Events",
        197 => "Current Pending Sectors",
        198 => "Offline Uncorrectable",
        199 => "UDMA CRC Errors",
        200 => "Write Error Rate",
        231 => "SSD Life Left",
        232 => "Endurance Remaining",
        233 => "Media Wearout Indicator",
        235 => "Good Block Count",
        241 => "Total LBAs Written",
        242 => "Total LBAs Read",
        _ => "Vendor Specific",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ata_attributes_pair_with_thresholds() {
        let mut values = vec![0u8; 512];
        let mut thresholds = vec![0u8; 512];
        values[2..14].copy_from_slice(&[5, 0x33, 0, 100, 100, 8, 0, 0, 0, 0, 0, 0]);
        values[14..26].copy_from_slice(&[197, 0x12, 0, 9, 9, 0, 0, 0, 0, 0, 0, 0]);
        thresholds[2..4].copy_from_slice(&[197, 10]);
        thresholds[14..16].copy_from_slice(&[5, 36]);

        let attrs = parse_ata(&values, &thresholds);
        assert_eq!(attrs.len(), 2);
        assert_eq!((attrs[0].id, attrs[0].threshold, attrs[0].raw), (5, 36, 8));
        assert!(!attrs[0].failing());
        assert!(attrs[1].failing());
        assert!(!Health::Ata(attrs).ok());
    }

    #[test]
    fn nvme_log_fields() {
        let mut log = vec![0u8; 512];
        log[1..3].copy_from_slice(&313u16.to_le_bytes());
        log[3] = 100;
        log[4] = 10;
        log[5] = 3;
        log[48] = 2;
        log[128] = 42;
        let h = parse_nvme(&log);
        assert_eq!(h.temperature_c, 40);
        assert_eq!(h.bytes_written, 1_024_000);
        assert_eq!(h.power_on_hours, 42);
        assert!(Health::Nvme(h).ok());
    }
}

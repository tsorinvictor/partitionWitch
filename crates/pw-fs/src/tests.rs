use pw_core::MemDisk;

use super::*;

fn put16(b: &mut [u8], at: usize, v: u16) {
    b[at..at + 2].copy_from_slice(&v.to_le_bytes());
}

fn put32(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_le_bytes());
}

fn put64(b: &mut [u8], at: usize, v: u64) {
    b[at..at + 8].copy_from_slice(&v.to_le_bytes());
}

fn probe_image(img: Vec<u8>) -> FsInfo {
    probe(&MemDisk::new(img, 512)).unwrap()
}

struct FatParams {
    spc: u8,
    reserved: u16,
    root_entries: u16,
    total: u32,
    fat_sectors: u32,
    fat32: bool,
}

fn fat_image(p: &FatParams, bpb_label: &[u8; 11]) -> Vec<u8> {
    let mut img = vec![0u8; p.total as usize * 512];
    let b = &mut img[..512];
    b[..3].copy_from_slice(&[0xEB, 0x3C, 0x90]);
    b[3..11].copy_from_slice(b"PWITCH  ");
    put16(b, 11, 512);
    b[13] = p.spc;
    put16(b, 14, p.reserved);
    b[16] = 2;
    put16(b, 17, p.root_entries);
    b[21] = 0xF8;
    if p.total < 0x10000 && !p.fat32 {
        put16(b, 19, p.total as u16);
    } else {
        put32(b, 32, p.total);
    }
    let ext = if p.fat32 {
        put32(b, 36, p.fat_sectors);
        put32(b, 44, 2);
        64
    } else {
        put16(b, 22, p.fat_sectors as u16);
        36
    };
    b[ext + 2] = 0x29;
    put32(b, ext + 3, 0x1234_ABCD);
    b[ext + 7..ext + 18].copy_from_slice(bpb_label);
    b[510] = 0x55;
    b[511] = 0xAA;
    img
}

fn dir_entry(name: &[u8; 11], attr: u8) -> [u8; 32] {
    let mut e = [0u8; 32];
    e[..11].copy_from_slice(name);
    e[11] = attr;
    e
}

fn set_fat12(fat: &mut [u8], n: usize, v: u16) {
    let at = n + n / 2;
    if n & 1 == 1 {
        fat[at] = (fat[at] & 0x0F) | ((v << 4) as u8);
        fat[at + 1] = (v >> 4) as u8;
    } else {
        fat[at] = v as u8;
        fat[at + 1] = (fat[at + 1] & 0xF0) | ((v >> 8) as u8 & 0x0F);
    }
}

#[test]
fn fat12_floppy() {
    let p = FatParams { spc: 1, reserved: 1, root_entries: 224, total: 2880, fat_sectors: 9, fat32: false };
    let mut img = fat_image(&p, b"NO NAME    ");
    let fat = &mut img[512..512 + 9 * 512];
    set_fat12(fat, 0, 0xFF8);
    set_fat12(fat, 1, 0xFFF);
    set_fat12(fat, 2, 3);
    set_fat12(fat, 3, 4);
    set_fat12(fat, 4, 0xFFF);
    set_fat12(fat, 7, 0xFFF);
    let root = (1 + 18) * 512;
    img[root] = 0xE5;
    img[root + 32..root + 64].copy_from_slice(&dir_entry(b"FLOPPY     ", 0x08));

    let info = probe_image(img);
    assert_eq!(info.kind, FsKind::Fat12);
    assert_eq!(info.label.as_deref(), Some("FLOPPY"));
    assert_eq!(info.serial.as_deref(), Some("1234-ABCD"));
    assert_eq!(info.total_bytes, Some(2847 * 512));
    assert_eq!(info.used_bytes, Some(4 * 512));
}

#[test]
fn fat16_falls_back_to_boot_sector_label() {
    let p = FatParams { spc: 4, reserved: 4, root_entries: 512, total: 20076, fat_sectors: 20, fat32: false };
    let mut img = fat_image(&p, b"BPBLABEL   ");
    let fat = 4 * 512;
    for n in 2..12 {
        put16(&mut img, fat + n * 2, 0xFFFF);
    }

    let info = probe_image(img);
    assert_eq!(info.kind, FsKind::Fat16);
    assert_eq!(info.label.as_deref(), Some("BPBLABEL"));
    assert_eq!(info.cluster_size, Some(2048));
    assert_eq!(info.used_bytes, Some(10 * 2048));
}

#[test]
fn fat32_reads_label_from_root_cluster() {
    let p = FatParams { spc: 1, reserved: 32, root_entries: 0, total: 67064, fat_sectors: 516, fat32: true };
    let mut img = fat_image(&p, b"NO NAME    ");
    let fat = 32 * 512;
    for (n, v) in [(2, 0x0FFF_FFFF), (3, 4), (4, 0x0FFF_FFFF), (100, 0x0FFF_FFF7)] {
        put32(&mut img, fat + n * 4, v);
    }
    let root = (32 + 2 * 516) * 512;
    img[root..root + 32].copy_from_slice(&dir_entry(b"BIGDISK    ", 0x08));

    let info = probe_image(img);
    assert_eq!(info.kind, FsKind::Fat32);
    assert_eq!(info.label.as_deref(), Some("BIGDISK"));
    assert_eq!(info.total_bytes, Some(66000 * 512));
    assert_eq!(info.used_bytes, Some(4 * 512));
}

#[test]
fn exfat_label_and_bitmap() {
    let cluster = 4096;
    let heap = 256 * 512;
    let mut img = vec![0u8; heap + 100 * cluster];
    let b = &mut img[..512];
    b[3..11].copy_from_slice(b"EXFAT   ");
    put32(b, 80, 128);
    put32(b, 84, 8);
    put32(b, 88, 256);
    put32(b, 92, 100);
    put32(b, 96, 4);
    put32(b, 100, 0xCAFE_F00D);
    b[108] = 9;
    b[109] = 3;
    for n in 2..=4 {
        put32(&mut img, 128 * 512 + n * 4, 0xFFFF_FFFF);
    }
    let root = heap + 2 * cluster;
    img[root] = 0x83;
    img[root + 1] = 5;
    for (i, c) in "EXVOL".encode_utf16().enumerate() {
        put16(&mut img, root + 2 + i * 2, c);
    }
    img[root + 32] = 0x81;
    put32(&mut img, root + 32 + 20, 2);
    put64(&mut img, root + 32 + 24, 13);
    img[heap..heap + 13].copy_from_slice(&[0xFF, 0x03, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xF1]);

    let info = probe_image(img);
    assert_eq!(info.kind, FsKind::ExFat);
    assert_eq!(info.label.as_deref(), Some("EXVOL"));
    assert_eq!(info.serial.as_deref(), Some("CAFE-F00D"));
    assert_eq!(info.used_bytes, Some(11 * 4096));
}

fn ntfs_attr(kind: u32, non_resident: bool, body: &[u8], data_size: u64) -> Vec<u8> {
    let header = if non_resident { 64 } else { 24 };
    let len = (header + body.len()).next_multiple_of(8);
    let mut a = vec![0u8; len];
    put32(&mut a, 0, kind);
    put32(&mut a, 4, len as u32);
    if non_resident {
        a[8] = 1;
        put16(&mut a, 32, 64);
        put64(&mut a, 48, data_size);
    } else {
        put32(&mut a, 16, body.len() as u32);
        put16(&mut a, 20, 24);
    }
    a[header..header + body.len()].copy_from_slice(body);
    a
}

fn ntfs_record(attr: &[u8]) -> Vec<u8> {
    let mut rec = vec![0u8; 1024];
    rec[..4].copy_from_slice(b"FILE");
    put16(&mut rec, 4, 48);
    put16(&mut rec, 6, 3);
    put16(&mut rec, 20, 56);
    put16(&mut rec, 48, 1);
    rec[56..56 + attr.len()].copy_from_slice(attr);
    put32(&mut rec, 56 + attr.len(), 0xFFFF_FFFF);
    for i in 1..3 {
        let end = i * 512;
        rec.copy_within(end - 2..end, 48 + i * 2);
        put16(&mut rec, end - 2, 1);
    }
    rec
}

fn ntfs_image() -> Vec<u8> {
    let cluster = 4096;
    let mut img = vec![0u8; 4 * 1024 * 1024];
    let b = &mut img[..512];
    b[3..11].copy_from_slice(b"NTFS    ");
    put16(b, 11, 512);
    b[13] = 8;
    put64(b, 40, 8192);
    put64(b, 48, 4);
    b[64] = 0xF6;
    put64(b, 72, 0x0011_2233_4455_6677);

    let name: Vec<u8> = "Data Ünïcode".encode_utf16().flat_map(u16::to_le_bytes).collect();
    let mft = 4 * cluster;
    let volume = ntfs_record(&ntfs_attr(0x60, false, &name, 0));
    img[mft + 3 * 1024..mft + 4 * 1024].copy_from_slice(&volume);
    let bitmap = ntfs_record(&ntfs_attr(0x80, true, &[0x11, 0x01, 0x0A, 0x00], 128));
    img[mft + 6 * 1024..mft + 7 * 1024].copy_from_slice(&bitmap);

    let at = 10 * cluster;
    img[at..at + 12].fill(0xFF);
    img[at + 12] = 0x0F;
    img
}

#[test]
fn ntfs_label_and_bitmap() {
    let info = probe_image(ntfs_image());
    assert_eq!(info.kind, FsKind::Ntfs);
    assert_eq!(info.label.as_deref(), Some("Data Ünïcode"));
    assert_eq!(info.serial.as_deref(), Some("4455-6677"));
    assert_eq!(info.total_bytes, Some(1024 * 4096));
    assert_eq!(info.used_bytes, Some(100 * 4096));
}

#[test]
fn torn_ntfs_record_hides_label_but_keeps_kind() {
    let mut img = ntfs_image();
    let volume_record_end = 4 * 4096 + 3 * 1024 + 512;
    img[volume_record_end - 1] ^= 0xFF;
    let info = probe_image(img);
    assert_eq!(info.kind, FsKind::Ntfs);
    assert_eq!(info.label, None);
    assert_eq!(info.used_bytes, Some(100 * 4096));
}

fn ext_image(compat: u32, incompat: u32) -> Vec<u8> {
    let mut img = vec![0u8; 8192];
    let sb = &mut img[1024..2048];
    put32(sb, 0x04, 262_144);
    put32(sb, 0x0C, 200_000);
    put32(sb, 0x18, 2);
    put16(sb, 0x38, 0xEF53);
    put32(sb, 0x5C, compat);
    put32(sb, 0x60, incompat);
    sb[0x68..0x78].copy_from_slice(&[0xAB; 16]);
    sb[0x78..0x7E].copy_from_slice(b"rootfs");
    img
}

#[test]
fn ext_versions_and_usage() {
    let ext4 = probe_image(ext_image(0x4, 0x40 | 0x200));
    assert_eq!(ext4.kind, FsKind::Ext4);
    assert_eq!(ext4.label.as_deref(), Some("rootfs"));
    assert_eq!(ext4.used_bytes, Some(62_144 * 4096));
    assert_eq!(probe_image(ext_image(0x4, 0)).kind, FsKind::Ext3);
    assert_eq!(probe_image(ext_image(0, 0)).kind, FsKind::Ext2);
}

#[test]
fn bitlocker_and_unknown() {
    let mut img = vec![0u8; 8192];
    assert_eq!(probe_image(img.clone()).kind, FsKind::Unknown);
    img[3..11].copy_from_slice(b"-FVE-FS-");
    assert_eq!(probe_image(img).kind, FsKind::BitLocker);
}

#[test]
fn bitmap_counting_masks_bits_past_the_end() {
    let disk = MemDisk::new(vec![0xFF; 16], 512);
    assert_eq!(count_set_bits(&disk, &[(Some(0), 16)], 13).unwrap(), 13);
    assert_eq!(count_set_bits(&disk, &[(None, 8), (Some(0), 8)], 128).unwrap(), 64);
    assert!(count_set_bits(&disk, &[(Some(0), 1)], 16).is_err());
}

fn ranges(img: Vec<u8>) -> Option<Vec<(u64, u64)>> {
    used_ranges(&MemDisk::new(img, 512)).unwrap()
}

#[test]
fn used_ranges_cover_structures_and_clusters_in_use() {
    let p = FatParams { spc: 1, reserved: 1, root_entries: 224, total: 2880, fat_sectors: 9, fat32: false };
    let mut img = fat_image(&p, b"NO NAME    ");
    for (n, v) in [(0, 0xFF8), (1, 0xFFF), (2, 3), (3, 4), (4, 0xFFF), (7, 0xFFF)] {
        set_fat12(&mut img[512..512 + 9 * 512], n, v);
    }
    let data = 33 * 512;
    assert_eq!(ranges(img), Some(vec![(0, data + 3 * 512), (data + 5 * 512, 512)]));

    let p = FatParams { spc: 1, reserved: 32, root_entries: 0, total: 67064, fat_sectors: 516, fat32: true };
    let mut img = fat_image(&p, b"NO NAME    ");
    for (n, v) in [(2, 0x0FFF_FFFF), (3, 4), (4, 0x0FFF_FFFF), (100, 0x0FFF_FFF7)] {
        put32(&mut img, 32 * 512 + n * 4, v);
    }
    let data = (32 + 2 * 516) * 512;
    assert_eq!(ranges(img), Some(vec![(0, data + 3 * 512)]), "bad clusters are left out");

    let mut img = ntfs_image();
    assert_eq!(ranges(img.clone()), Some(vec![(0, 100 * 4096)]));
    img.extend([0; 512]);
    assert_eq!(ranges(img), Some(vec![(0, 100 * 4096), (1024 * 4096, 512)]), "the backup boot sector");

    assert_eq!(ranges(vec![0; 8192]), None);
}

#[test]
fn exfat_used_ranges_follow_the_bitmap() {
    let cluster = 4096;
    let heap = 256 * 512;
    let mut img = vec![0u8; heap + 100 * cluster];
    let b = &mut img[..512];
    b[3..11].copy_from_slice(b"EXFAT   ");
    put32(b, 80, 128);
    put32(b, 84, 8);
    put32(b, 88, 256);
    put32(b, 92, 100);
    put32(b, 96, 4);
    b[108] = 9;
    b[109] = 3;
    for n in 2..=4 {
        put32(&mut img, 128 * 512 + n * 4, 0xFFFF_FFFF);
    }
    let root = heap + 2 * cluster;
    img[root] = 0x81;
    put32(&mut img, root + 20, 2);
    put64(&mut img, root + 24, 13);
    img[heap..heap + 13].copy_from_slice(&[0xFF, 0x03, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xF1]);
    let found = ranges(img).unwrap();
    assert_eq!(found, vec![(0, heap as u64 + 10 * 4096), (heap as u64 + 96 * 4096, 4096)]);
}

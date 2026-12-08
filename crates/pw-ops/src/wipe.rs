use std::{
    io,
    sync::atomic::{AtomicBool, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use pw_core::{BlockDevice, MIB};

use crate::WipeMethod;

const CHUNK: u64 = 4 * MIB;

enum Pass {
    Fill(u8),
    Random,
}

/// xorshift64*: fast and good enough to overwrite data; this is not for cryptography.
struct Noise(u64);

impl Noise {
    fn fill(&mut self, buf: &mut [u8]) {
        for chunk in buf.chunks_mut(8) {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            let v = self.0.wrapping_mul(0x2545_F491_4F6C_DD1D).to_le_bytes();
            chunk.copy_from_slice(&v[..chunk.len()]);
        }
    }
}

/// Overwrites `len` bytes of `dev` from `offset`, reporting progress from 0 to 1. Stops early when `cancel` is set.
pub fn wipe(
    dev: &dyn BlockDevice,
    offset: u64,
    len: u64,
    method: WipeMethod,
    progress: &mut dyn FnMut(f32),
    cancel: &AtomicBool,
) -> io::Result<()> {
    let passes = match method {
        WipeMethod::Zeros => vec![Pass::Fill(0)],
        WipeMethod::Ones => vec![Pass::Fill(0xFF)],
        WipeMethod::Random => vec![Pass::Random],
        WipeMethod::ThreePass => vec![Pass::Fill(0), Pass::Fill(0xFF), Pass::Random],
    };
    let seed = SystemTime::now().duration_since(UNIX_EPOCH).map_or(1, |d| d.as_nanos() as u64) | 1;
    let mut noise = Noise(seed);
    let mut buf = vec![0u8; len.min(CHUNK) as usize];
    let total = (len * passes.len() as u64).max(1) as f64;
    for (n, pass) in passes.iter().enumerate() {
        if let Pass::Fill(byte) = pass {
            buf.fill(*byte);
        }
        let mut done = 0;
        while done < len {
            if cancel.load(Ordering::Relaxed) {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "The wipe was cancelled before it finished."));
            }
            let size = (len - done).min(CHUNK) as usize;
            if let Pass::Random = pass {
                noise.fill(&mut buf[..size]);
            }
            dev.write_at(offset + done, &buf[..size])?;
            done += size as u64;
            progress(((n as u64 * len + done) as f64 / total) as f32);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use pw_core::MemDisk;

    use super::*;

    fn run(method: WipeMethod) -> (MemDisk, Vec<f32>) {
        let disk = MemDisk::new(vec![0x5A; 10 * MIB as usize], 512);
        let mut seen = Vec::new();
        wipe(&disk, 1024, 9 * MIB, method, &mut |f| seen.push(f), &AtomicBool::new(false)).unwrap();
        (disk, seen)
    }

    #[test]
    fn fills_only_the_range() {
        let (disk, seen) = run(WipeMethod::Ones);
        assert_eq!(disk.read_vec(1023, 2).unwrap(), vec![0x5A, 0xFF]);
        assert_eq!(disk.read_vec(1024 + 9 * MIB - 1, 2).unwrap(), vec![0xFF, 0x5A]);
        assert_eq!(seen.last(), Some(&1.0));
    }

    #[test]
    fn three_passes_end_with_random_data() {
        let (disk, seen) = run(WipeMethod::ThreePass);
        let data = disk.read_vec(1024, 4096).unwrap();
        assert!(data.iter().any(|&b| b != 0) && data.iter().any(|&b| b != 0xFF));
        assert!(seen.windows(2).all(|w| w[0] <= w[1]));
        assert_eq!(seen.len(), 9);
    }

    #[test]
    fn cancel_stops_the_wipe() {
        let disk = MemDisk::new(vec![0x5A; MIB as usize], 512);
        let cancel = AtomicBool::new(true);
        assert!(wipe(&disk, 0, MIB, WipeMethod::Zeros, &mut |_| {}, &cancel).is_err());
        assert_eq!(disk.read_vec(0, 1).unwrap(), vec![0x5A]);
    }
}

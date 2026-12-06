//! An empty FAT32 filesystem for a new XBOOTLDR partition, written as a few
//! regions instead of with mkfs (the recovery's BusyBox has none). Ported
//! from Orchard's `install_device.py` (`fat32_regions`): one sector per
//! cluster, 8 reserved sectors, two FATs, the root directory in cluster 2.

use anyhow::{Result, ensure};

const RESERVED: u64 = 8;
const FATS: u64 = 2;

fn put16(b: &mut [u8], at: usize, v: u16) {
    b[at..at + 2].copy_from_slice(&v.to_le_bytes());
}

fn put32(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_le_bytes());
}

/// `(offset, bytes)` to write on a zero-or-garbage partition of `blocks`
/// sectors of `sector` bytes. Everything a FAT32 reader looks at is covered.
pub fn regions(
    blocks: u64,
    sector: u64,
    volume_id: u32,
    label: &[u8; 11],
) -> Result<Vec<(u64, Vec<u8>)>> {
    let s = usize::try_from(sector)?;
    let mut fat_sectors = 1u64;
    let clusters = loop {
        let clusters = blocks - RESERVED - FATS * fat_sectors;
        let needed = ((clusters + 2) * 4).div_ceil(sector);
        if needed <= fat_sectors {
            break clusters;
        }
        fat_sectors = needed;
    };
    ensure!(
        clusters >= 65525,
        "boot partition is too small for FAT32 ({clusters} clusters)"
    );

    let mut boot = vec![0u8; s];
    boot[0..3].copy_from_slice(&[0xeb, 0x58, 0x90]);
    boot[3..11].copy_from_slice(b"LOI     ");
    put16(&mut boot, 11, u16::try_from(sector)?); // bytes per sector
    boot[13] = 1; // sectors per cluster
    put16(&mut boot, 14, RESERVED as u16);
    boot[16] = FATS as u8;
    boot[21] = 0xf8; // media: fixed disk
    put16(&mut boot, 24, 32); // sectors per track
    put16(&mut boot, 26, 64); // heads
    put32(&mut boot, 32, u32::try_from(blocks)?);
    put32(&mut boot, 36, u32::try_from(fat_sectors)?);
    put32(&mut boot, 44, 2); // root directory cluster
    put16(&mut boot, 48, 1); // FSInfo sector
    put16(&mut boot, 50, 6); // backup boot sector
    boot[64] = 0x80;
    boot[66] = 0x29;
    put32(&mut boot, 67, volume_id);
    boot[71..82].copy_from_slice(label);
    boot[82..90].copy_from_slice(b"FAT32   ");
    boot[510..512].copy_from_slice(&[0x55, 0xaa]);

    let mut fsinfo = vec![0u8; s];
    put32(&mut fsinfo, 0, 0x4161_5252);
    put32(&mut fsinfo, 484, 0x6141_7272);
    put32(&mut fsinfo, 488, u32::try_from(clusters - 1)?); // free clusters
    put32(&mut fsinfo, 492, 3); // next free cluster
    put32(&mut fsinfo, 508, 0xaa55_0000);

    let mut fat = vec![0u8; usize::try_from(fat_sectors * sector)?];
    put32(&mut fat, 0, 0x0fff_fff8);
    put32(&mut fat, 4, 0x0fff_ffff);
    put32(&mut fat, 8, 0x0fff_ffff); // root directory: one cluster, end of chain

    let mut out = vec![
        (0, boot.clone()),
        (sector, fsinfo.clone()),
        (6 * sector, boot),
        (7 * sector, fsinfo),
    ];
    for index in 0..FATS {
        out.push(((RESERVED + index * fat_sectors) * sector, fat.clone()));
    }
    out.push(((RESERVED + FATS * fat_sectors) * sector, vec![0u8; s]));
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lays_out_a_1gib_fat32_with_4k_sectors() {
        let blocks = (1u64 << 30) / 4096;
        let r = regions(blocks, 4096, 0x1234_5678, b"LOI_BOOT   ").unwrap();
        let boot = &r[0].1;
        assert_eq!(&boot[82..90], b"FAT32   ");
        assert_eq!(u16::from_le_bytes([boot[11], boot[12]]), 4096);
        let fat_sectors = u32::from_le_bytes(boot[36..40].try_into().unwrap()) as u64;
        // Enough FAT entries for every cluster.
        let clusters = blocks - 8 - 2 * fat_sectors;
        assert!(fat_sectors * 4096 / 4 >= clusters + 2);
        // Root cluster sits right after the two FATs, inside the partition.
        let (root_at, root) = r.last().unwrap();
        assert_eq!(*root_at, (8 + 2 * fat_sectors) * 4096);
        assert!(root_at + root.len() as u64 <= blocks * 4096);
        assert_eq!(r[2].0, 6 * 4096); // backup boot sector
    }

    #[test]
    fn refuses_tiny_partitions() {
        assert!(regions(1000, 4096, 1, b"LOI_BOOT   ").is_err());
    }
}

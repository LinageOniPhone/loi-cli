//! Android boot ramdisk for the Orchard/m1n1 path.
//!
//! m1n1 loads one `initrd` (BLS entries may list several, concatenated). The
//! kernel unpacks concatenated cpio archives in order, so the initrd is the
//! generic first-stage ramdisk (Android's `init`, from an `init_boot.img`)
//! followed by a vendor ramdisk whose entries win:
//!
//! ```text
//! /fstab.apple_a11                      first-stage mount table
//! /first_stage_ramdisk/fstab.apple_a11  same, for force_normal_boot layouts
//! /lib/modules/{*.ko,modules.dep,modules.load,...}  every kernel module
//! /lib/firmware/{apple,brcm}/...        board firmware for drivers probed early
//! ```

use std::fs;
use std::io::{self, Write};
use std::path::Path;

use flate2::Compression;
use flate2::write::GzEncoder;
use walkdir::WalkDir;

const BOOT_MAGIC: &[u8; 8] = b"ANDROID!";
/// Boot image header v3+ fixes the page size.
const V3_PAGE: usize = 4096;
const CPIO_MAGIC: &str = "070701";

fn invalid(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

fn u32_at(buf: &[u8], off: usize) -> io::Result<usize> {
    buf.get(off..off + 4)
        .map(|b| u32::from_le_bytes(b.try_into().expect("4 bytes")) as usize)
        .ok_or_else(|| invalid("truncated boot image header"))
}

fn align(n: usize, page: usize) -> usize {
    n.div_ceil(page) * page
}

/// The (compressed) ramdisk inside an Android `boot.img`/`init_boot.img`, or
/// the input unchanged when it is already a bare ramdisk.
pub fn generic_ramdisk(image: &[u8]) -> io::Result<&[u8]> {
    if !image.starts_with(BOOT_MAGIC) {
        return Ok(image);
    }
    let kernel_size = u32_at(image, 8)?;
    let (ramdisk_size, page) = match u32_at(image, 40)? {
        // v0-v2: ramdisk_size at 16, page_size at 36.
        0..=2 => (u32_at(image, 16)?, u32_at(image, 36)?),
        // v3/v4: ramdisk_size at 12, fixed 4 KiB pages.
        3 | 4 => (u32_at(image, 12)?, V3_PAGE),
        v => return Err(invalid(format!("unsupported boot image header v{v}"))),
    };
    if ramdisk_size == 0 || page == 0 {
        return Err(invalid("boot image has no ramdisk"));
    }
    let start = page + align(kernel_size, page);
    image
        .get(start..start + ramdisk_size)
        .ok_or_else(|| invalid("boot image ramdisk is truncated"))
}

/// Minimal `newc` cpio writer (the format the kernel's initramfs unpacker reads).
#[derive(Default)]
pub struct Cpio {
    buf: Vec<u8>,
    ino: u32,
}

impl Cpio {
    fn entry(&mut self, name: &str, mode: u32, data: &[u8]) {
        self.ino += 1;
        let header = format!(
            "{CPIO_MAGIC}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}",
            self.ino,
            mode,
            0, // uid
            0, // gid
            1, // nlink
            0, // mtime: reproducible output
            data.len(),
            0,
            0,
            0,
            0,
            name.len() + 1,
            0, // check
        );
        self.buf.extend_from_slice(header.as_bytes());
        self.buf.extend_from_slice(name.as_bytes());
        self.buf.push(0);
        self.pad();
        self.buf.extend_from_slice(data);
        self.pad();
    }

    fn pad(&mut self) {
        self.buf.resize(self.buf.len().next_multiple_of(4), 0);
    }

    pub fn dir(&mut self, name: &str) {
        self.entry(name, 0o040755, &[]);
    }

    pub fn file(&mut self, name: &str, data: &[u8]) {
        self.entry(name, 0o100644, data);
    }

    /// Adds `name` and its missing parent directories.
    pub fn file_with_parents(&mut self, name: &str, data: &[u8], made: &mut Vec<String>) {
        let mut prefix = String::new();
        for part in name
            .split('/')
            .rev()
            .skip(1)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
        {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(part);
            if !made.contains(&prefix) {
                self.dir(&prefix);
                made.push(prefix.clone());
            }
        }
        self.file(name, data);
    }

    pub fn finish(mut self) -> Vec<u8> {
        self.entry("TRAILER!!!", 0, &[]);
        self.buf
    }
}

/// Inputs for the vendor half of the initrd.
pub struct VendorRamdisk<'a> {
    pub fstab: &'a Path,
    /// Flat module directory (loi-kbuild `ramdisk-modules/`).
    pub modules: &'a Path,
    /// Override the module load order for the alternate A11 GPU build.
    pub module_load: Option<&'a str>,
    /// `vendor/firmware` of a `loi ipsw prepare` bundle, if built.
    pub firmware: Option<&'a Path>,
    /// Optional `debug_ramdisk/adb_debug.prop` from a `userdebug` LineageOS build.
    /// When present, packs `/force_debuggable` + `/adb_debug.prop` so unlocked
    /// (`androidboot.verifiedbootstate=orange`) boots get `ro.debuggable=1` and
    /// `ro.adb.secure=0`.
    pub adb_debug_prop: Option<&'a Path>,
}

impl VendorRamdisk<'_> {
    /// gzip-compressed cpio archive.
    pub fn build(&self) -> io::Result<Vec<u8>> {
        let mut cpio = Cpio::default();
        let mut made = Vec::new();
        let fstab = fs::read(self.fstab)?;
        let fstab_name = self
            .fstab
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| invalid("fstab has no file name"))?;
        cpio.file(fstab_name, &fstab);
        cpio.file_with_parents(
            &format!("first_stage_ramdisk/{fstab_name}"),
            &fstab,
            &mut made,
        );

        add_tree(
            &mut cpio,
            &mut made,
            self.modules,
            "lib/modules",
            self.module_load,
        )?;
        if let Some(firmware) = self.firmware {
            add_tree(&mut cpio, &mut made, firmware, "lib/firmware", None)?;
        }
        if let Some(prop_path) = self.adb_debug_prop {
            let prop_bytes = fs::read(prop_path)?;
            cpio.file("force_debuggable", &[]);
            cpio.file("adb_debug.prop", &prop_bytes);
            cpio.file_with_parents("first_stage_ramdisk/force_debuggable", &[], &mut made);
            cpio.file_with_parents("first_stage_ramdisk/adb_debug.prop", &prop_bytes, &mut made);
        }

        let mut gz = GzEncoder::new(Vec::new(), Compression::best());
        gz.write_all(&cpio.finish())?;
        gz.finish()
    }
}

/// Adds every regular file under `src` at `dest/<relative path>`, in sorted order.
fn add_tree(
    cpio: &mut Cpio,
    made: &mut Vec<String>,
    src: &Path,
    dest: &str,
    module_load: Option<&str>,
) -> io::Result<()> {
    for entry in WalkDir::new(src).sort_by_file_name() {
        let entry = entry.map_err(io::Error::other)?;
        if !entry.file_type().is_file() {
            continue;
        }
        let rel = entry
            .path()
            .strip_prefix(src)
            .map_err(io::Error::other)?
            .to_str()
            .ok_or_else(|| invalid("non-UTF-8 path"))?;
        let data = match (rel, module_load) {
            ("modules.load", Some(contents)) => contents.as_bytes().to_vec(),
            _ => fs::read(entry.path())?,
        };
        cpio.file_with_parents(&format!("{dest}/{rel}"), &data, made);
    }
    Ok(())
}

/// The initrd m1n1 loads: generic first-stage ramdisk, then the vendor ramdisk.
pub fn initrd(generic: &[u8], vendor: &[u8]) -> Vec<u8> {
    [generic, vendor].concat()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn boot_v4(kernel: &[u8], ramdisk: &[u8]) -> Vec<u8> {
        let mut img = vec![0u8; V3_PAGE];
        img[..8].copy_from_slice(BOOT_MAGIC);
        img[8..12].copy_from_slice(&(kernel.len() as u32).to_le_bytes());
        img[12..16].copy_from_slice(&(ramdisk.len() as u32).to_le_bytes());
        img[40..44].copy_from_slice(&4u32.to_le_bytes());
        img.extend_from_slice(kernel);
        img.resize(align(img.len(), V3_PAGE), 0);
        img.extend_from_slice(ramdisk);
        img
    }

    #[test]
    fn extracts_ramdisk_from_init_boot_v4() {
        let img = boot_v4(b"", b"\x02\x21\x4c\x18lz4-ramdisk");
        assert_eq!(
            generic_ramdisk(&img).unwrap(),
            b"\x02\x21\x4c\x18lz4-ramdisk"
        );
        let img = boot_v4(&[7; 5000], b"rd");
        assert_eq!(generic_ramdisk(&img).unwrap(), b"rd");
        assert_eq!(generic_ramdisk(b"raw").unwrap(), b"raw");
    }

    #[test]
    fn cpio_is_newc_aligned_and_terminated() {
        let mut cpio = Cpio::default();
        let mut made = Vec::new();
        cpio.file_with_parents("lib/modules/a.ko", b"abc", &mut made);
        let out = cpio.finish();
        assert!(out.starts_with(b"070701"));
        assert_eq!(out.len() % 4, 0);
        assert_eq!(made, ["lib", "lib/modules"]);
        let text = String::from_utf8_lossy(&out);
        assert!(text.contains("lib/modules/a.ko\0") && text.contains("TRAILER!!!\0"));
    }

    #[test]
    fn vendor_ramdisk_unpacks_with_cpio() {
        let tmp = tempfile::tempdir().unwrap();
        let fstab = tmp.path().join("fstab.apple_a11");
        fs::write(
            &fstab,
            "/dev/block/by-name/loi_system /system erofs ro wait,first_stage_mount\n",
        )
        .unwrap();
        let modules = tmp.path().join("mods");
        fs::create_dir(&modules).unwrap();
        fs::write(modules.join("modules.load"), "nvme-apple.ko\n").unwrap();
        let firmware = tmp.path().join("fw");
        fs::create_dir_all(firmware.join("brcm")).unwrap();
        fs::write(firmware.join("brcm/x.bin"), [1, 2, 3]).unwrap();

        let gz = VendorRamdisk {
            fstab: &fstab,
            modules: &modules,
            module_load: Some("powervr.ko\n"),
            firmware: Some(&firmware),
            adb_debug_prop: None,
        }
        .build()
        .unwrap();
        let mut cpio = Vec::new();
        io::copy(&mut flate2::read::GzDecoder::new(&gz[..]), &mut cpio).unwrap();
        assert!(
            cpio.windows(b"powervr.ko\n".len())
                .any(|s| s == b"powervr.ko\n")
        );
        assert!(
            !cpio
                .windows(b"nvme-apple.ko\n".len())
                .any(|s| s == b"nvme-apple.ko\n")
        );
        let names: Vec<String> = String::from_utf8_lossy(&cpio)
            .split('\0')
            .filter_map(|s| s.get(110..).map(str::to_owned))
            .collect();
        for want in [
            "fstab.apple_a11",
            "first_stage_ramdisk/fstab.apple_a11",
            "lib/modules/modules.load",
            "lib/firmware/brcm/x.bin",
        ] {
            assert!(
                names.iter().any(|n| n == want),
                "{want} missing from {names:?}"
            );
        }
    }
}

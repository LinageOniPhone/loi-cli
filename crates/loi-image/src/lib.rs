//! Turn a system image in any common distribution format into the raw
//! filesystem image written to the `loi_system` partition.
//!
//! LineageOS builds produce raw (or sparse) `system.img`; GSIs ship as raw,
//! Android sparse, `.img.xz`, `.img.zst` or a zip holding `system.img`.
//! Layers are peeled until a raw ext4/EROFS image remains. Decoders are pure
//! Rust so the host CLI needs no C libraries on macOS, Linux or WSL.

use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

use loi_core::gsi::{GsiFormat, detect_format};

const SPARSE_HEADER_LEN: usize = 28;
const CHUNK_RAW: u16 = 0xCAC1;
const CHUNK_FILL: u16 = 0xCAC2;
const CHUNK_DONT_CARE: u16 = 0xCAC3;
const CHUNK_CRC32: u16 = 0xCAC4;
/// Names tried, in order, inside a zip archive.
const ZIP_SYSTEM_NAMES: [&str; 2] = ["system.img", "system_raw.img"];
/// Archives inside archives beyond this depth are rejected.
const MAX_LAYERS: usize = 4;

fn invalid(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

/// Writes the raw filesystem image of `input` to `output` and returns the
/// formats peeled off on the way (outermost first), ending with the filesystem.
pub fn materialize(input: &Path, output: &Path) -> io::Result<Vec<GsiFormat>> {
    let dir = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(dir)?;
    let mut layers = Vec::new();
    // Intermediate layers live next to the output so large images stay on one disk.
    let mut current: Option<tempfile::NamedTempFile> = None;
    for _ in 0..MAX_LAYERS {
        let src = current.as_ref().map_or(input, |t| t.path());
        let format = sniff(src)?;
        layers.push(format);
        let next = tempfile::NamedTempFile::new_in(dir)?;
        match format {
            GsiFormat::RawErofs | GsiFormat::RawExt4 => {
                match current {
                    Some(tmp) => {
                        let _file = tmp.persist(output).map_err(|e| e.error)?;
                        // Temp files are created 0600; a partition image is ordinary data.
                        #[cfg(unix)]
                        _file
                            .set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o644))?;
                    }
                    None => copy_file(src, output)?,
                }
                return Ok(layers);
            }
            GsiFormat::UnknownRaw => {
                return Err(invalid(format!(
                    "{} is not an ext4 or EROFS system image (layers: {layers:?})",
                    input.display()
                )));
            }
            GsiFormat::AndroidSparse => unsparse(src, next.path())?,
            GsiFormat::CompressedXz => {
                let mut reader = BufReader::new(File::open(src)?);
                let mut writer = BufWriter::new(File::create(next.path())?);
                lzma_rs::xz_decompress(&mut reader, &mut writer)
                    .map_err(|e| invalid(format!("xz: {e}")))?;
                writer.flush()?;
            }
            GsiFormat::CompressedZstd => {
                let mut decoder =
                    ruzstd::decoding::StreamingDecoder::new(BufReader::new(File::open(src)?))
                        .map_err(|e| invalid(format!("zstd: {e}")))?;
                io::copy(
                    &mut decoder,
                    &mut BufWriter::new(File::create(next.path())?),
                )?;
            }
            GsiFormat::Zip => extract_system_from_zip(src, next.path())?,
        }
        current = Some(next);
    }
    Err(invalid(format!(
        "more than {MAX_LAYERS} nested layers in {}",
        input.display()
    )))
}

fn sniff(path: &Path) -> io::Result<GsiFormat> {
    let mut header = Vec::with_capacity(4096);
    File::open(path)?.take(4096).read_to_end(&mut header)?;
    if header.is_empty() {
        return Err(invalid(format!("{} is empty", path.display())));
    }
    Ok(detect_format(&header).0)
}

fn copy_file(src: &Path, dst: &Path) -> io::Result<()> {
    fs::copy(src, dst).map(|_| ())
}

fn extract_system_from_zip(src: &Path, dst: &Path) -> io::Result<()> {
    let mut archive = zip::ZipArchive::new(File::open(src)?).map_err(io::Error::other)?;
    let name = ZIP_SYSTEM_NAMES
        .iter()
        .find_map(|want| {
            archive
                .file_names()
                .find(|n| n.rsplit('/').next() == Some(*want))
                .map(str::to_owned)
        })
        .ok_or_else(|| invalid(format!("no {ZIP_SYSTEM_NAMES:?} in {}", src.display())))?;
    let mut entry = archive.by_name(&name).map_err(io::Error::other)?;
    io::copy(&mut entry, &mut BufWriter::new(File::create(dst)?))?;
    Ok(())
}

fn u16_at(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}

fn u32_at(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(b[off..off + 4].try_into().expect("4 bytes"))
}

/// Expands an Android sparse image (libsparse format v1) into a raw image.
pub fn unsparse(src: &Path, dst: &Path) -> io::Result<()> {
    let mut input = BufReader::new(File::open(src)?);
    let mut header = [0u8; SPARSE_HEADER_LEN];
    input.read_exact(&mut header)?;
    let file_hdr = usize::from(u16_at(&header, 8));
    let chunk_hdr = usize::from(u16_at(&header, 10));
    let block = u64::from(u32_at(&header, 12));
    let total_blocks = u64::from(u32_at(&header, 16));
    let chunks = u32_at(&header, 20);
    if file_hdr < SPARSE_HEADER_LEN || chunk_hdr < 12 || block == 0 || block % 4 != 0 {
        return Err(invalid("malformed sparse header"));
    }
    input.seek_relative((file_hdr - SPARSE_HEADER_LEN) as i64)?;

    let mut out = BufWriter::new(File::create(dst)?);
    let mut written_blocks = 0u64;
    let mut chunk = vec![0u8; chunk_hdr];
    for _ in 0..chunks {
        input.read_exact(&mut chunk)?;
        let (kind, blocks, total) = (
            u16_at(&chunk, 0),
            u64::from(u32_at(&chunk, 4)),
            u64::from(u32_at(&chunk, 8)),
        );
        let bytes = blocks * block;
        match kind {
            CHUNK_RAW => {
                if total != chunk_hdr as u64 + bytes {
                    return Err(invalid("sparse raw chunk size mismatch"));
                }
                io::copy(&mut (&mut input).take(bytes), &mut out)?;
            }
            CHUNK_FILL => {
                let mut fill = [0u8; 4];
                input.read_exact(&mut fill)?;
                let pattern: Vec<u8> = fill.iter().copied().cycle().take(block as usize).collect();
                for _ in 0..blocks {
                    out.write_all(&pattern)?;
                }
            }
            CHUNK_DONT_CARE => {
                out.flush()?;
                out.get_mut().seek(SeekFrom::Current(bytes as i64))?;
            }
            CHUNK_CRC32 => input.seek_relative(4)?,
            other => return Err(invalid(format!("unknown sparse chunk type {other:#x}"))),
        }
        if kind != CHUNK_CRC32 {
            written_blocks += blocks;
        }
    }
    if written_blocks != total_blocks {
        return Err(invalid(format!(
            "sparse image covers {written_blocks} of {total_blocks} blocks"
        )));
    }
    out.flush()?;
    // A trailing don't-care chunk only seeks; set_len makes the size exact.
    out.get_mut().set_len(total_blocks * block)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const BLOCK: usize = 4096;

    /// A tiny "ext4" image: zeros with the superblock magic at 1080.
    fn ext4_image(blocks: usize) -> Vec<u8> {
        let mut img = vec![0u8; blocks * BLOCK];
        img[1080..1082].copy_from_slice(&0xEF53u16.to_le_bytes());
        img[blocks * BLOCK - 1] = 0xAB;
        img
    }

    fn chunk(kind: u16, blocks: u32, payload: &[u8]) -> Vec<u8> {
        let mut c = Vec::new();
        c.extend_from_slice(&kind.to_le_bytes());
        c.extend_from_slice(&0u16.to_le_bytes());
        c.extend_from_slice(&blocks.to_le_bytes());
        c.extend_from_slice(&((12 + payload.len()) as u32).to_le_bytes());
        c.extend_from_slice(payload);
        c
    }

    /// raw(2 blocks) + fill(1 block of 0xAABBCCDD) + don't care(1) + crc.
    fn sparse_of(raw: &[u8]) -> (Vec<u8>, Vec<u8>) {
        let chunks = [
            chunk(CHUNK_RAW, 2, &raw[..2 * BLOCK]),
            chunk(CHUNK_FILL, 1, &[0xDD, 0xCC, 0xBB, 0xAA]),
            chunk(CHUNK_DONT_CARE, 1, &[]),
            chunk(CHUNK_CRC32, 0, &[0; 4]),
        ];
        let mut img = Vec::new();
        img.extend_from_slice(&0xED26_FF3Au32.to_le_bytes());
        img.extend_from_slice(&1u16.to_le_bytes());
        img.extend_from_slice(&0u16.to_le_bytes());
        img.extend_from_slice(&28u16.to_le_bytes());
        img.extend_from_slice(&12u16.to_le_bytes());
        img.extend_from_slice(&(BLOCK as u32).to_le_bytes());
        img.extend_from_slice(&4u32.to_le_bytes());
        img.extend_from_slice(&(chunks.len() as u32).to_le_bytes());
        img.extend_from_slice(&0u32.to_le_bytes());
        chunks.iter().for_each(|c| img.extend_from_slice(c));

        let mut expanded = raw[..2 * BLOCK].to_vec();
        expanded.extend([0xDD, 0xCC, 0xBB, 0xAA].iter().cycle().take(BLOCK));
        expanded.extend(std::iter::repeat_n(0, BLOCK));
        (img, expanded)
    }

    #[test]
    fn unpacks_sparse_inside_xz_inside_zip() {
        let tmp = tempfile::tempdir().unwrap();
        let (sparse, expanded) = sparse_of(&ext4_image(2));

        let mut xz = Vec::new();
        lzma_rs::xz_compress(&mut &sparse[..], &mut xz).unwrap();
        let zip_path = tmp.path().join("gsi.zip");
        let mut zw = zip::ZipWriter::new(File::create(&zip_path).unwrap());
        zw.start_file("out/system.img", zip::write::SimpleFileOptions::default())
            .unwrap();
        zw.write_all(&xz).unwrap();
        zw.finish().unwrap();

        let out = tmp.path().join("images/system.img");
        let layers = materialize(&zip_path, &out).unwrap();
        assert_eq!(
            layers,
            [
                GsiFormat::Zip,
                GsiFormat::CompressedXz,
                GsiFormat::AndroidSparse,
                GsiFormat::RawExt4
            ]
        );
        assert_eq!(fs::read(&out).unwrap(), expanded);
    }

    #[test]
    fn copies_raw_images_and_rejects_unknown_data() {
        let tmp = tempfile::tempdir().unwrap();
        let raw = tmp.path().join("system.img");
        fs::write(&raw, ext4_image(1)).unwrap();
        let out = tmp.path().join("copy.img");
        assert_eq!(materialize(&raw, &out).unwrap(), [GsiFormat::RawExt4]);
        assert_eq!(fs::read(&out).unwrap(), ext4_image(1));

        let junk = tmp.path().join("junk.bin");
        fs::write(&junk, [7u8; 5000]).unwrap();
        assert!(materialize(&junk, &tmp.path().join("x.img")).is_err());
    }
}

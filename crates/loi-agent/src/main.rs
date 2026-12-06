//! `loi-agent`: runs inside the RAM recovery on the phone during `loi install`.
//! The host drives it with `orchard exec -- loi-agent ...` and pushes files to
//! `/run/loi` with `orchard push`. Every command prints one JSON line
//! (`loi_core::agent`). Nothing is written before `apply` has re-read the live
//! partition table and checked the host's plan against it; APFS and every
//! partition the plan doesn't create are never written.

mod disk;
mod fat32;

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use clap::{Parser, Subcommand};
use loi_core::agent::{
    Applied, BootFiles, CreatedPartition, PROTOCOL, STAGING_DIR, Status, USERDATA_WIPE_BYTES,
    WRITE_ALIGN, Written,
};
use loi_core::{LABEL_USERDATA, PartitionPlan, XBOOTLDR_TYPE_GUID};
use serde::Serialize;
use sha2::{Digest, Sha256};

#[derive(Debug, Parser)]
#[command(
    name = "loi-agent",
    version,
    about = "RAM-recovery agent on the iPhone X: inspects and writes the disk for `loi install`"
)]
struct AgentCli {
    /// The internal disk (default: the only NVMe namespace)
    #[arg(long, global = true)]
    disk: Option<String>,
    #[command(subcommand)]
    command: AgentCommand,
}

#[derive(Debug, Subcommand)]
enum AgentCommand {
    /// Agent identity and protocol version
    Status,
    /// The partition table as a loi DiskSnapshot (read-only)
    Inspect,
    /// Check a plan against the live table without writing
    VerifyPlan {
        #[arg(long)]
        plan: PathBuf,
    },
    /// Create the plan's partitions, format a new XBOOTLDR and wipe userdata's head
    Apply {
        #[arg(long)]
        plan: PathBuf,
    },
    /// Write a pushed chunk into a partition created by `apply`, then delete the chunk
    Write {
        #[arg(long)]
        label: String,
        #[arg(long)]
        offset: u64,
        #[arg(long)]
        sha256: String,
        chunk: PathBuf,
    },
    /// Write zeros into a range of a partition created by `apply`
    Zero {
        #[arg(long)]
        label: String,
        #[arg(long)]
        offset: u64,
        #[arg(long)]
        bytes: u64,
    },
    /// Unpack a pushed tar of boot files onto the XBOOTLDR partition
    BootFiles {
        #[arg(long)]
        sha256: String,
        /// Set `default <PATTERN>` in /loader/loader.conf
        #[arg(long)]
        default: Option<String>,
        tar: PathBuf,
    },
}

fn emit<T: Serialize>(value: &T) -> Result<()> {
    println!("{}", serde_json::to_string(value)?);
    Ok(())
}

fn main() -> Result<()> {
    let cli = AgentCli::parse();
    let disk = || cli.disk.clone().map_or_else(disk::default_disk, Ok);
    match cli.command {
        AgentCommand::Status => emit(&Status {
            agent: "loi-agent".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            protocol: PROTOCOL,
            arch: std::env::consts::ARCH.into(),
            disk: disk().ok(),
        }),
        AgentCommand::Inspect => emit(&disk::read(&disk()?)?.snapshot),
        AgentCommand::VerifyPlan { plan } => {
            let plan = load_plan(&plan)?;
            check_plan(&plan, &disk::read(&plan.device_path)?)?;
            emit(&serde_json::json!({"verified": plan.actions.len()}))
        }
        AgentCommand::Apply { plan } => emit(&apply(&load_plan(&plan)?)?),
        AgentCommand::Write {
            label,
            offset,
            sha256,
            chunk,
        } => emit(&write_chunk(&disk()?, &label, offset, &sha256, &chunk)?),
        AgentCommand::Zero {
            label,
            offset,
            bytes,
        } => emit(&zero(&disk()?, &label, offset, bytes)?),
        AgentCommand::BootFiles {
            sha256,
            default,
            tar,
        } => emit(&boot_files(&disk()?, &sha256, default.as_deref(), &tar)?),
    }
}

fn load_plan(path: &Path) -> Result<PartitionPlan> {
    serde_json::from_str(
        &fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?,
    )
    .context("not a loi partition plan")
}

/// The plan's own checks (fingerprint, free space, APFS) plus: no partition
/// with a planned label exists yet, so a second run can't stack copies.
fn check_plan(plan: &PartitionPlan, live: &disk::Table) -> Result<()> {
    plan.verify_against(&live.snapshot)?;
    for action in &plan.actions {
        ensure!(
            live.by_label(&action.label).is_err(),
            "{} already exists; this disk was installed before",
            action.label
        );
    }
    Ok(())
}

fn sha256_file(path: &Path) -> Result<String> {
    let mut hasher = Sha256::new();
    std::io::copy(&mut File::open(path)?, &mut hasher)?;
    Ok(hex::encode(hasher.finalize()))
}

fn apply(plan: &PartitionPlan) -> Result<Applied> {
    let disk = &plan.device_path;
    let live = disk::read(disk)?;
    check_plan(plan, &live)?;
    let sector = live.snapshot.block_size;

    let used: Vec<u32> = live.snapshot.partitions.iter().map(|p| p.index).collect();
    let mut free = (1..=128).filter(|n| !used.contains(n));
    disk::run("blockdev", &["--setrw", disk])?;
    let mut numbers = Vec::new();
    for action in &plan.actions {
        let number = free.next().context("no free GPT entry")?;
        let line = format!(
            "start={}, size={}, type={}, uuid={}, name=\"{}\"\n",
            action.start_lba,
            action.end_lba - action.start_lba + 1,
            action.type_guid,
            action.partuuid,
            action.label
        );
        disk::run_with_input(
            "sfdisk",
            &["--no-reread", "-N", &number.to_string(), disk],
            Some(&line),
        )?;
        numbers.push(number);
    }
    // The kernel may refuse the re-read while it settles; the node wait decides.
    let _ = disk::run("blockdev", &["--rereadpt", disk]);
    let deadline = Instant::now() + Duration::from_secs(15);
    let table = loop {
        let table = disk::read(disk)?;
        if numbers
            .iter()
            .all(|n| table.node(*n).is_some_and(|node| Path::new(node).exists()))
        {
            break table;
        }
        ensure!(
            Instant::now() < deadline,
            "new partition nodes did not appear"
        );
        thread::sleep(Duration::from_millis(200));
    };

    let mut created = Vec::new();
    for action in &plan.actions {
        let (part, node) = table.by_label(&action.label)?;
        ensure!(
            part.start_lba == action.start_lba
                && part.end_lba == action.end_lba
                && part.partuuid.as_deref() == Some(action.partuuid.to_ascii_lowercase().as_str()),
            "{} is not as planned after writing the table",
            action.label
        );
        disk::run("blockdev", &["--setrw", node])?;
        if action.type_guid.eq_ignore_ascii_case(XBOOTLDR_TYPE_GUID) {
            let blocks = action.end_lba - action.start_lba + 1;
            let volume_id = u32::from_str_radix(&action.partuuid.replace('-', "")[..8], 16)?;
            let mut file = OpenOptions::new().write(true).open(node)?;
            for (offset, bytes) in fat32::regions(blocks, sector, volume_id, b"LOI_BOOT   ")? {
                file.seek(SeekFrom::Start(offset))?;
                file.write_all(&bytes)?;
            }
            file.sync_all()?;
        }
        if action.label == LABEL_USERDATA {
            zero_range(node, 0, USERDATA_WIPE_BYTES)?;
        }
        created.push(CreatedPartition {
            label: action.label.clone(),
            node: node.to_owned(),
            partuuid: action.partuuid.to_ascii_lowercase(),
        });
    }
    Ok(Applied {
        partitions: created,
    })
}

/// A partition this install created: `apply` names them, nothing else is writable.
fn target(disk: &str, label: &str, offset: u64, bytes: u64) -> Result<String> {
    ensure!(
        [
            loi_core::LABEL_SYSTEM,
            loi_core::LABEL_VENDOR,
            loi_core::LABEL_USERDATA
        ]
        .contains(&label),
        "{label} is not a partition loi writes images to"
    );
    ensure!(
        offset.is_multiple_of(WRITE_ALIGN),
        "offset {offset} is not 4 KiB aligned"
    );
    let table = disk::read(disk)?;
    let (part, node) = table.by_label(label)?;
    ensure!(
        offset + bytes <= table.bytes(part),
        "{bytes} bytes at {offset} run past the end of {label} ({} bytes)",
        table.bytes(part)
    );
    Ok(node.to_owned())
}

fn read_back(node: &str, offset: u64, bytes: u64) -> Result<String> {
    let mut file = File::open(node)?;
    file.seek(SeekFrom::Start(offset))?;
    let mut hasher = Sha256::new();
    let copied = std::io::copy(&mut file.take(bytes), &mut hasher)?;
    ensure!(copied == bytes, "short read-back from {node}");
    Ok(hex::encode(hasher.finalize()))
}

fn write_chunk(
    disk: &str,
    label: &str,
    offset: u64,
    sha256: &str,
    chunk: &Path,
) -> Result<Written> {
    ensure!(
        chunk.starts_with(STAGING_DIR),
        "chunks are read from {STAGING_DIR} only"
    );
    let actual = sha256_file(chunk)?;
    ensure!(
        actual.eq_ignore_ascii_case(sha256),
        "chunk {} has sha256 {actual}, expected {sha256}",
        chunk.display()
    );
    let bytes = fs::metadata(chunk)?.len();
    let node = target(disk, label, offset, bytes)?;
    {
        let mut out = OpenOptions::new().write(true).open(&node)?;
        out.seek(SeekFrom::Start(offset))?;
        std::io::copy(&mut File::open(chunk)?, &mut out)?;
        out.sync_all()?;
    }
    let back = read_back(&node, offset, bytes)?;
    ensure!(back == actual, "{label} at {offset}: read back {back}");
    fs::remove_file(chunk)?;
    Ok(Written {
        label: label.into(),
        offset,
        bytes,
        sha256: back,
    })
}

fn zero_range(node: &str, offset: u64, bytes: u64) -> Result<()> {
    let block = vec![0u8; 1 << 20];
    let mut out = OpenOptions::new().write(true).open(node)?;
    out.seek(SeekFrom::Start(offset))?;
    let mut left = bytes;
    while left > 0 {
        let n = left.min(block.len() as u64) as usize;
        out.write_all(&block[..n])?;
        left -= n as u64;
    }
    out.sync_all()?;
    Ok(())
}

fn zero(disk: &str, label: &str, offset: u64, bytes: u64) -> Result<Written> {
    let node = target(disk, label, offset, bytes)?;
    zero_range(&node, offset, bytes)?;
    Ok(Written {
        label: label.into(),
        offset,
        bytes,
        sha256: read_back(&node, offset, bytes)?,
    })
}

fn boot_files(disk: &str, sha256: &str, default: Option<&str>, tar: &Path) -> Result<BootFiles> {
    ensure!(
        tar.starts_with(STAGING_DIR),
        "boot files are read from {STAGING_DIR} only"
    );
    let actual = sha256_file(tar)?;
    ensure!(
        actual.eq_ignore_ascii_case(sha256),
        "boot tar has sha256 {actual}, expected {sha256}"
    );
    let table = disk::read(disk)?;
    let boots: Vec<_> = table
        .snapshot
        .partitions
        .iter()
        .filter(|p| p.is_xbootldr())
        .collect();
    let part = match boots.as_slice() {
        [one] => *one,
        [] => bail!("no XBOOTLDR partition"),
        _ => bail!("several XBOOTLDR partitions"),
    };
    let node = table.node(part.index).context("XBOOTLDR has no node")?;
    let mount = Path::new(STAGING_DIR).join("boot");
    fs::create_dir_all(&mount)?;
    disk::run("mount", &["-t", "vfat", node, &mount.to_string_lossy()])?;
    let result = unpack_boot(tar, &mount, default);
    let _ = disk::run("sync", &[]);
    let unmounted = disk::run("umount", &[&mount.to_string_lossy()]);
    let (files, default) = result?;
    unmounted?;
    fs::remove_file(tar)?;
    Ok(BootFiles {
        node: node.into(),
        files,
        default,
    })
}

/// Unpacks regular files and directories only; `unpack_in` refuses absolute
/// paths and `..`, so nothing lands outside the boot partition.
fn unpack_boot(
    tar: &Path,
    root: &Path,
    default: Option<&str>,
) -> Result<(Vec<String>, Option<String>)> {
    let mut archive = tar::Archive::new(File::open(tar)?);
    let mut files = Vec::new();
    for entry in archive.entries()? {
        let mut entry = entry?;
        let kind = entry.header().entry_type();
        ensure!(
            kind.is_file() || kind.is_dir(),
            "boot tar may hold only files and directories"
        );
        let path = entry.path()?.to_string_lossy().into_owned();
        ensure!(entry.unpack_in(root)?, "unsafe path {path} in boot tar");
        if kind.is_file() {
            files.push(path);
        }
    }
    let default = match default {
        Some(pattern) => {
            let conf = root.join("loader/loader.conf");
            let old = fs::read_to_string(&conf).unwrap_or_default();
            let mut lines: Vec<String> = old
                .lines()
                .filter(|l| l.split_whitespace().next() != Some("default"))
                .map(str::to_owned)
                .collect();
            let line = format!("default {pattern}");
            lines.insert(0, line.clone());
            fs::create_dir_all(conf.parent().context("loader dir")?)?;
            fs::write(&conf, lines.join("\n") + "\n")?;
            Some(line)
        }
        None => None,
    };
    Ok((files, default))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unpacks_boot_tar_and_sets_default_entry() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("boot");
        fs::create_dir_all(root.join("loader")).unwrap();
        fs::write(
            root.join("loader/loader.conf"),
            "timeout 3\ndefault omarchy-*\n",
        )
        .unwrap();
        let tar_path = tmp.path().join("boot.tar");
        let mut builder = tar::Builder::new(File::create(&tar_path).unwrap());
        let mut header = tar::Header::new_gnu();
        header.set_size(5);
        header.set_mode(0o644);
        builder
            .append_data(&mut header, "lineage24-abcd/7.3.0/linux", &b"hello"[..])
            .unwrap();
        builder.finish().unwrap();
        drop(builder);

        let (files, default) = unpack_boot(&tar_path, &root, Some("lineage24-abcd-*")).unwrap();
        assert_eq!(files, ["lineage24-abcd/7.3.0/linux"]);
        assert_eq!(default.as_deref(), Some("default lineage24-abcd-*"));
        assert_eq!(
            fs::read_to_string(root.join("loader/loader.conf")).unwrap(),
            "default lineage24-abcd-*\ntimeout 3\n"
        );
        assert_eq!(
            fs::read(root.join("lineage24-abcd/7.3.0/linux")).unwrap(),
            b"hello"
        );
    }

    #[test]
    fn refuses_tar_paths_outside_the_partition() {
        let tmp = tempfile::tempdir().unwrap();
        let tar_path = tmp.path().join("evil.tar");
        let mut data = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut data);
            let mut header = tar::Header::new_gnu();
            header.set_size(1);
            header.set_mode(0o644);
            // Builder refuses `..` itself; write the name raw.
            header.as_gnu_mut().unwrap().name[..9].copy_from_slice(b"../escape");
            header.set_cksum();
            builder.append(&header, &b"x"[..]).unwrap();
            builder.finish().unwrap();
        }
        fs::write(&tar_path, data).unwrap();
        let root = tmp.path().join("boot");
        fs::create_dir_all(&root).unwrap();
        assert!(unpack_boot(&tar_path, &root, None).is_err());
        assert!(!tmp.path().join("escape").exists());
    }
}

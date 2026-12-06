//! The internal disk as the recovery sees it, read with `sfdisk --json`.

use std::fs;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail, ensure};
use loi_core::{DiskPartition, DiskSnapshot};
use serde::Deserialize;
use sha2::{Digest, Sha256};

#[derive(Deserialize)]
struct SfdiskDoc {
    partitiontable: serde_json::Value,
}

#[derive(Deserialize)]
struct SfdiskTable {
    label: String,
    device: String,
    firstlba: u64,
    lastlba: u64,
    sectorsize: Option<u64>,
    #[serde(default)]
    partitions: Vec<SfdiskPartition>,
}

#[derive(Deserialize)]
struct SfdiskPartition {
    node: String,
    start: u64,
    size: u64,
    #[serde(rename = "type")]
    type_guid: String,
    uuid: Option<String>,
    name: Option<String>,
}

/// A partition table read once: the snapshot plus the device nodes behind it.
pub struct Table {
    pub snapshot: DiskSnapshot,
    nodes: Vec<(u32, String)>,
}

impl Table {
    pub fn node(&self, index: u32) -> Option<&str> {
        self.nodes
            .iter()
            .find(|(i, _)| *i == index)
            .map(|(_, n)| n.as_str())
    }

    pub fn by_label(&self, label: &str) -> Result<(&DiskPartition, &str)> {
        let mut found = self.snapshot.partitions.iter().filter(|p| p.label == label);
        let part = found
            .next()
            .with_context(|| format!("no partition named {label}"))?;
        ensure!(
            found.next().is_none(),
            "more than one partition named {label}"
        );
        Ok((
            part,
            self.node(part.index).context("partition has no node")?,
        ))
    }

    pub fn bytes(&self, part: &DiskPartition) -> u64 {
        (part.end_lba - part.start_lba + 1) * self.snapshot.block_size
    }
}

fn index_of(node: &str) -> Result<u32> {
    let digits: String = node
        .chars()
        .rev()
        .take_while(char::is_ascii_digit)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    digits
        .parse()
        .with_context(|| format!("partition node {node} has no number"))
}

/// Parses `sfdisk --json` output. `total_bytes` is the disk's size from sysfs.
/// The fingerprint is the SHA-256 of the table as sfdisk reports it, so any
/// change to the table (an added, moved or renamed partition) changes it.
pub fn parse(json: &str, total_bytes: u64, fallback_sector: u64) -> Result<Table> {
    let doc: SfdiskDoc = serde_json::from_str(json).context("unexpected sfdisk --json output")?;
    let fingerprint = format!(
        "sha256:{}",
        hex::encode(Sha256::digest(serde_json::to_vec(&doc.partitiontable)?))
    );
    let table: SfdiskTable = serde_json::from_value(doc.partitiontable)?;
    ensure!(
        table.label == "gpt",
        "{} has a {} table, not GPT",
        table.device,
        table.label
    );
    let block_size = table.sectorsize.unwrap_or(fallback_sector);
    let mut partitions = Vec::new();
    let mut nodes = Vec::new();
    for p in table.partitions {
        let index = index_of(&p.node)?;
        ensure!(p.size > 0, "{} is empty", p.node);
        partitions.push(DiskPartition {
            index,
            label: p.name.unwrap_or_default(),
            type_guid: p.type_guid.to_ascii_uppercase(),
            start_lba: p.start,
            end_lba: p.start + p.size - 1,
            partuuid: p.uuid.map(|u| u.to_ascii_lowercase()),
        });
        nodes.push((index, p.node));
    }
    Ok(Table {
        snapshot: DiskSnapshot {
            device_path: table.device,
            block_size,
            total_lbas: total_bytes / block_size,
            first_usable_lba: table.firstlba,
            last_usable_lba: table.lastlba,
            table_fingerprint: fingerprint,
            partitions,
        },
        nodes,
    })
}

/// The internal NVMe namespace: `nvme0n1` on A11 (`asp*` on older SoCs is out of scope).
pub fn default_disk() -> Result<String> {
    let mut disks: Vec<String> = fs::read_dir("/sys/class/block")?
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("nvme") && n.ends_with("n1") && !n.contains('p'))
        .collect();
    disks.sort();
    match disks.as_slice() {
        [one] => Ok(format!("/dev/{one}")),
        [] => bail!("no internal NVMe disk (is nvme-apple loaded?)"),
        many => bail!("several NVMe disks ({many:?}); pass --disk"),
    }
}

fn sysfs_u64(path: &Path) -> Result<u64> {
    fs::read_to_string(path)
        .with_context(|| format!("reading {}", path.display()))?
        .trim()
        .parse()
        .with_context(|| format!("{} is not a number", path.display()))
}

pub fn read(disk: &str) -> Result<Table> {
    let name = disk.trim_start_matches("/dev/");
    let sys = Path::new("/sys/class/block").join(name);
    let total = sysfs_u64(&sys.join("size"))? * 512;
    let sector = sysfs_u64(&sys.join("queue/logical_block_size"))?;
    let json = run("sfdisk", &["--json", disk])?;
    parse(&json, total, sector)
}

/// Runs a recovery tool and returns its stdout; fails with its stderr.
pub fn run(program: &str, args: &[&str]) -> Result<String> {
    run_with_input(program, args, None)
}

pub fn run_with_input(program: &str, args: &[&str], input: Option<&str>) -> Result<String> {
    use std::io::Write;
    use std::process::Stdio;
    let mut child = Command::new(program)
        .args(args)
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("failed to start {program}"))?;
    if let Some(text) = input {
        child
            .stdin
            .take()
            .context("stdin")?
            .write_all(text.as_bytes())?;
    }
    let out = child.wait_with_output()?;
    ensure!(
        out.status.success(),
        "{program} {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    pub const SAMPLE: &str = r#"{
   "partitiontable": {
      "label": "gpt",
      "id": "5A1F0C2E-0000-4000-8000-000000000001",
      "device": "/dev/nvme0n1",
      "unit": "sectors",
      "firstlba": 6,
      "lastlba": 15624994,
      "sectorsize": 4096,
      "partitions": [
         {"node": "/dev/nvme0n1p1", "start": 6, "size": 10485760,
          "type": "7C3457EF-0000-11AA-AA11-00306543ECAC",
          "uuid": "A1B2C3D4-0000-4000-8000-000000000002", "name": "Container"}
      ]
   }
}"#;

    #[test]
    fn parses_sfdisk_json_into_a_snapshot() {
        let table = parse(SAMPLE, 15625000 * 4096, 512).unwrap();
        let s = &table.snapshot;
        assert_eq!(s.device_path, "/dev/nvme0n1");
        assert_eq!(s.block_size, 4096);
        assert_eq!(s.total_lbas, 15625000);
        assert_eq!(s.partitions[0].end_lba, 10485765);
        assert!(s.partitions[0].is_apfs());
        assert_eq!(
            s.partitions[0].partuuid.as_deref(),
            Some("a1b2c3d4-0000-4000-8000-000000000002")
        );
        assert_eq!(table.node(1), Some("/dev/nvme0n1p1"));
        assert_eq!(table.by_label("Container").unwrap().1, "/dev/nvme0n1p1");
        assert!(table.by_label("loi_system").is_err());

        let renamed = SAMPLE.replace("Container", "Other");
        assert_ne!(
            parse(&renamed, 15625000 * 4096, 512)
                .unwrap()
                .snapshot
                .table_fingerprint,
            s.table_fingerprint
        );
    }

    #[test]
    fn refuses_non_gpt_tables() {
        let dos = SAMPLE.replace("\"gpt\"", "\"dos\"");
        assert!(parse(&dos, 1 << 30, 512).is_err());
    }
}

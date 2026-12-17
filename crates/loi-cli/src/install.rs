//! `loi install`: put a `loi build` onto the phone's internal disk.
//!
//! The phone runs the loi RAM recovery (`loi build --only recovery`), booted
//! with `orchard run`. From then on the host only uses `orchard exec` (run
//! `loi-agent`) and `orchard push` (copy a file, SHA-256 checked), so device
//! transport stays Orchard's. Steps:
//!
//! 1. `loi-agent inspect`: the live GPT.
//! 2. Plan the Android partitions in free space (`loi_core::plan_android_layout`);
//!    confirm with the user.
//! 3. `loi-agent apply`: re-checks the plan against the live table, creates the
//!    partitions, formats a new XBOOTLDR, wipes userdata's head (Android
//!    formats /data on first boot).
//! 4. vendor.img and system.img, in 32 MiB chunks, each written and read back;
//!    all-zero runs are written on the phone without crossing USB.
//! 5. The boot files and BLS entry (`root=PARTUUID=` of loi_system) onto
//!    XBOOTLDR, made m1n1's default.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use loi_core::agent::{
    Applied, BootFiles, CHUNK_BYTES, CreatedPartition, PROTOCOL, STAGING_DIR, Status, Written,
};
use loi_core::{
    AppleBoard, DiskSnapshot, LABEL_SYSTEM, LABEL_VENDOR, M1n1BootEntry, PartitionPlan,
    PartitionPlanRequest, plan_android_layout, render_boot_cfg,
};
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};

use crate::build::{self, RECOVERY_PAYLOAD};

/// What was installed (entry, PARTUUIDs), kept in `out/<board>/`.
pub const RECORD: &str = "install-record.json";

/// The phone, as `loi install` talks to it.
pub trait Device {
    /// Runs `loi-agent ARGS` on the phone and returns its JSON line.
    fn agent(&mut self, args: &[String]) -> Result<String>;
    /// Copies a local file to `remote` on the phone.
    fn push(&mut self, local: &Path, remote: &str) -> Result<()>;
}

/// The real phone, through the workspace's `orchard` launcher.
pub struct Orchard {
    pub checkout: PathBuf,
}

impl Orchard {
    fn command(&self) -> Command {
        loi_ipsw::orchard_command(&self.checkout)
    }
}

impl Device for Orchard {
    fn agent(&mut self, args: &[String]) -> Result<String> {
        let out = self
            .command()
            .args(["exec", "--", "loi-agent"])
            .args(args)
            .stdin(Stdio::null())
            .stderr(Stdio::inherit())
            .output()
            .context("failed to run orchard exec")?;
        ensure!(
            out.status.success(),
            "loi-agent {} failed ({})",
            args.join(" "),
            out.status
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        stdout
            .lines()
            .rev()
            .find(|l| l.trim_start().starts_with('{'))
            .map(str::to_owned)
            .with_context(|| format!("loi-agent {} printed no JSON", args.join(" ")))
    }

    fn push(&mut self, local: &Path, remote: &str) -> Result<()> {
        build::exec(self.command().arg("push").arg(local).arg(remote), None)
    }
}

/// A stand-in phone for `--dry-run`: answers from a disk snapshot and prints
/// every command the real install would run.
pub struct Simulated {
    pub disk: DiskSnapshot,
    pushed: HashMap<String, Vec<u8>>,
    pub commands: Vec<String>,
}

impl Simulated {
    pub fn new(disk: DiskSnapshot) -> Self {
        Self {
            disk,
            pushed: HashMap::new(),
            commands: Vec::new(),
        }
    }

    fn arg<'a>(args: &'a [String], name: &str) -> Result<&'a str> {
        args.iter()
            .position(|a| a == name)
            .and_then(|i| args.get(i + 1))
            .map(String::as_str)
            .with_context(|| format!("missing {name}"))
    }
}

impl Device for Simulated {
    fn agent(&mut self, args: &[String]) -> Result<String> {
        self.commands
            .push(format!("orchard exec -- loi-agent {}", args.join(" ")));
        let answer = match args.first().map(String::as_str) {
            Some("status") => serde_json::to_string(&Status {
                agent: "loi-agent".into(),
                version: "simulated".into(),
                protocol: PROTOCOL,
                arch: "aarch64".into(),
                disk: Some(self.disk.device_path.clone()),
            })?,
            Some("inspect") => serde_json::to_string(&self.disk)?,
            Some("apply") => {
                let plan: PartitionPlan =
                    serde_json::from_slice(&self.pushed[Self::arg(args, "--plan")?])?;
                let first = self
                    .disk
                    .partitions
                    .iter()
                    .map(|p| p.index)
                    .max()
                    .unwrap_or(0)
                    + 1;
                serde_json::to_string(&Applied {
                    partitions: plan
                        .actions
                        .iter()
                        .zip(first..)
                        .map(|(a, n)| CreatedPartition {
                            label: a.label.clone(),
                            node: format!("{}p{n}", self.disk.device_path),
                            partuuid: a.partuuid.clone(),
                        })
                        .collect(),
                })?
            }
            Some("write") => {
                let chunk = args.last().context("chunk")?;
                serde_json::to_string(&Written {
                    label: Self::arg(args, "--label")?.into(),
                    offset: Self::arg(args, "--offset")?.parse()?,
                    bytes: self.pushed.remove(chunk).context("chunk not pushed")?.len() as u64,
                    sha256: Self::arg(args, "--sha256")?.into(),
                })?
            }
            Some("zero") => serde_json::to_string(&Written {
                label: Self::arg(args, "--label")?.into(),
                offset: Self::arg(args, "--offset")?.parse()?,
                bytes: Self::arg(args, "--bytes")?.parse()?,
                sha256: String::new(),
            })?,
            Some("boot-files") => serde_json::to_string(&BootFiles {
                node: format!("{}p?", self.disk.device_path),
                files: Vec::new(),
                default: Self::arg(args, "--default")
                    .ok()
                    .map(|p| format!("default {p}")),
            })?,
            other => bail!("simulated agent has no command {other:?}"),
        };
        Ok(answer)
    }

    fn push(&mut self, local: &Path, remote: &str) -> Result<()> {
        self.commands
            .push(format!("orchard push {} {remote}", local.display()));
        // Only plans and chunk sizes matter to the simulation.
        let data = if remote.ends_with(".json") {
            fs::read(local)?
        } else {
            vec![0; fs::metadata(local)?.len() as usize]
        };
        self.pushed.insert(remote.into(), data);
        Ok(())
    }
}

fn call<T: DeserializeOwned>(dev: &mut dyn Device, args: &[&str]) -> Result<T> {
    let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
    let line = dev.agent(&args)?;
    serde_json::from_str(&line).with_context(|| format!("unexpected loi-agent answer: {line}"))
}

fn staged(name: &str) -> String {
    format!("{STAGING_DIR}/{name}")
}

/// What `loi build` produced for one board.
pub struct Inputs {
    pub system: PathBuf,
    pub vendor: PathBuf,
    pub linux: PathBuf,
    pub initrd: PathBuf,
    pub dtb: PathBuf,
    pub kernel_release: String,
}

impl Inputs {
    pub fn locate(out: &Path, board: &AppleBoard) -> Result<Self> {
        let dir = out.join(board.board_id);
        let images = dir.join("images");
        let boot = dir.join("boot");
        let inputs = Self {
            system: images.join("system.img"),
            vendor: images.join("vendor.img"),
            linux: boot.join("linux"),
            initrd: boot.join("initrd"),
            dtb: boot.join(board.dtb_name),
            kernel_release: fs::read_to_string(boot.join(build::KERNEL_RELEASE))
                .with_context(|| {
                    format!(
                        "{} has no kernel release; run `loi build --only boot`",
                        boot.display()
                    )
                })?
                .trim()
                .to_owned(),
        };
        for (path, step) in [
            (&inputs.system, "images"),
            (&inputs.vendor, "images"),
            (&inputs.linux, "boot"),
            (&inputs.initrd, "boot"),
            (&inputs.dtb, "boot"),
        ] {
            ensure!(
                path.is_file(),
                "{} missing; run `loi build --only {step}`",
                path.display()
            );
        }
        Ok(inputs)
    }
}

pub struct InstallRequest {
    pub workspace: Option<PathBuf>,
    pub board: String,
    pub layout: PartitionPlanRequest,
    /// Simulate against a disk snapshot JSON (`loi-agent inspect` output) instead of a phone.
    pub dry_run_disk: Option<PathBuf>,
    /// The recovery is already running; don't `orchard run` it.
    pub no_boot: bool,
    /// Only overwrite the existing `loi_vendor` partition without repartitioning.
    pub update_vendor: bool,
    /// Only overwrite the existing `loi_system` partition without repartitioning.
    pub update_system: bool,
    /// Pass `--busy-cpu` to `orchard run` when booting recovery.
    pub busy_cpu: bool,
    /// Don't ask before writing the partition table.
    pub yes: bool,
}

pub fn run(req: InstallRequest) -> Result<()> {
    let ws = build::paths(req.workspace)?;
    let board = AppleBoard::lookup(&req.board)?;
    let inputs = Inputs::locate(&ws.out, &board)?;
    let staging = tempfile::Builder::new()
        .prefix(".loi-install-")
        .tempdir_in(&ws.out)?;

    if let Some(disk_json) = req.dry_run_disk {
        let disk: DiskSnapshot = serde_json::from_str(
            &fs::read_to_string(&disk_json)
                .with_context(|| format!("reading {}", disk_json.display()))?,
        )?;
        let mut dev = Simulated::new(disk);
        let result = install(
            &mut dev,
            &board,
            &inputs,
            &req.layout,
            staging.path(),
            &|_| Ok(true),
        );
        println!("\nCommands the install would run:");
        for c in &dev.commands {
            println!("  {c}");
        }
        return result.map(|_| ());
    }

    let mut dev = Orchard {
        checkout: ws.orchard.clone(),
    };
    if !req.no_boot {
        let payload = ws.out.join(RECOVERY_PAYLOAD);
        ensure!(
            payload.join("init").is_file(),
            "{} missing; run `loi build --only recovery`",
            payload.display()
        );
        println!("Waiting for DFU mode (05ac:1227) without forcing Recovery Mode...");
        loop {
            // Poll `orchard devices --json` ourselves until DFU appears so `orchard run`
            // never kicks iOS into Recovery Mode.
            loop {
                let out = dev.command().args(["devices", "--json"]).output().ok();
                let is_dfu = out
                    .as_ref()
                    .filter(|o| o.status.success())
                    .and_then(|o| serde_json::from_slice::<serde_json::Value>(&o.stdout).ok())
                    .and_then(|v| v["devices"][0]["mode"].as_str().map(|m| m == "dfu"))
                    .unwrap_or(false);
                if is_dfu {
                    break;
                }
                thread::sleep(Duration::from_millis(500));
            }
            println!("DFU detected! Booting loi recovery...");
            let mut cmd = dev.command();
            cmd.args(["run", "--palera1n", "--device", board.board_id]);
            if req.busy_cpu {
                cmd.arg("--busy-cpu");
            }
            cmd.arg(&payload);
            let status = cmd.status().context("failed to run orchard run")?;
            if status.success() {
                break;
            }
            if status.code() == Some(8) {
                println!("A11 checkm8 missed the race; re-enter DFU to retry automatically...");
                continue;
            }
            ensure!(status.success(), "orchard run failed ({status})");
        }
    }
    wait_for_agent(&mut dev)?;
    if req.update_vendor || req.update_system {
        let disk: DiskSnapshot = call(&mut dev, &["inspect"])?;
        let mut targets: Vec<(&str, &Path, u32)> = Vec::new();
        if req.update_vendor {
            let part = disk
                .partitions
                .iter()
                .find(|p| p.label == LABEL_VENDOR)
                .with_context(|| {
                    format!(
                        "no existing `{LABEL_VENDOR}` partition on {}",
                        disk.device_path
                    )
                })?;
            let part_bytes = (part.end_lba - part.start_lba + 1) * disk.block_size;
            let img_bytes = fs::metadata(&inputs.vendor)?.len();
            ensure!(
                img_bytes <= part_bytes,
                "{} ({img_bytes} bytes) does not fit existing {LABEL_VENDOR} ({part_bytes} bytes)",
                inputs.vendor.display()
            );
            targets.push((LABEL_VENDOR, inputs.vendor.as_path(), part.index));
        }
        if req.update_system {
            let part = disk
                .partitions
                .iter()
                .find(|p| p.label == LABEL_SYSTEM)
                .with_context(|| {
                    format!(
                        "no existing `{LABEL_SYSTEM}` partition on {}",
                        disk.device_path
                    )
                })?;
            let part_bytes = (part.end_lba - part.start_lba + 1) * disk.block_size;
            let img_bytes = fs::metadata(&inputs.system)?.len();
            ensure!(
                img_bytes <= part_bytes,
                "{} ({img_bytes} bytes) does not fit existing {LABEL_SYSTEM} ({part_bytes} bytes)",
                inputs.system.display()
            );
            targets.push((LABEL_SYSTEM, inputs.system.as_path(), part.index));
        }

        // Recovery marks the NVMe disk and its partitions read-only at boot; unlock the disk
        // and ONLY the requested partition(s) while keeping APFS and all other partitions read-only.
        let mut unlock = format!("blockdev --setrw {}", disk.device_path);
        for p in &disk.partitions {
            let is_target = targets.iter().any(|(_, _, idx)| *idx == p.index);
            let flag = if is_target { "--setrw" } else { "--setro" };
            unlock.push_str(&format!(
                " && blockdev {flag} {}p{}",
                disk.device_path, p.index
            ));
        }
        let status = dev
            .command()
            .args(["exec", "--", "sh", "-c", &unlock])
            .status()
            .context("failed to unlock target partition(s)")?;
        ensure!(
            status.success(),
            "unlocking target partition(s) failed ({status})"
        );

        for (label, image, index) in &targets {
            let img_bytes = fs::metadata(image)?.len();
            println!(
                "Updating existing {label} (#{index} on {}, {} MiB)...",
                disk.device_path,
                img_bytes >> 20
            );
            stream_image(&mut dev, label, image, staging.path())?;
        }
        let names: Vec<&str> = targets.iter().map(|(l, _, _)| *l).collect();
        println!(
            "Updated {}. Boot with `loi launch --board {}`.",
            names.join(" + "),
            board.board_id
        );
        return Ok(());
    }
    let yes = req.yes;
    let installed = install(
        &mut dev,
        &board,
        &inputs,
        &req.layout,
        staging.path(),
        &|plan| {
            if yes { Ok(true) } else { confirm(plan) }
        },
    )?;
    let record = ws.out.join(board.board_id).join(RECORD);
    fs::write(&record, serde_json::to_vec_pretty(&installed)?)?;
    println!("install record: {}", record.display());
    Ok(())
}

fn wait_for_agent(dev: &mut dyn Device) -> Result<Status> {
    let deadline = Instant::now() + Duration::from_secs(180);
    loop {
        match call::<Status>(dev, &["status"]) {
            Ok(status) => {
                ensure!(
                    status.protocol == PROTOCOL,
                    "the phone runs loi-agent protocol {}, this loi speaks {PROTOCOL}; rebuild the recovery",
                    status.protocol
                );
                return Ok(status);
            }
            Err(e) if Instant::now() < deadline => {
                eprintln!("waiting for the recovery: {e:#}");
                thread::sleep(Duration::from_secs(5));
            }
            Err(e) => return Err(e.context("the recovery did not answer within 3 minutes")),
        }
    }
}

fn confirm(plan: &PartitionPlan) -> Result<bool> {
    print!(
        "Write these partitions to {}? APFS and every existing partition stay as they are. Type yes: ",
        plan.device_path
    );
    io::stdout().flush()?;
    let mut answer = String::new();
    io::stdin().lock().read_line(&mut answer)?;
    Ok(answer.trim() == "yes")
}

/// The installed system, as the boot entry names it.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct Installed {
    pub entry: M1n1BootEntry,
    pub partitions: Vec<CreatedPartition>,
}

pub fn install(
    dev: &mut dyn Device,
    board: &AppleBoard,
    inputs: &Inputs,
    layout: &PartitionPlanRequest,
    staging: &Path,
    confirm: &dyn Fn(&PartitionPlan) -> Result<bool>,
) -> Result<Installed> {
    let disk: DiskSnapshot = call(dev, &["inspect"])?;
    let plan = plan_android_layout(&disk, layout)?;
    for (label, image) in [
        (LABEL_SYSTEM, &inputs.system),
        (LABEL_VENDOR, &inputs.vendor),
    ] {
        let size = plan
            .action(label)
            .context("plan lacks a partition")?
            .size_bytes;
        let bytes = fs::metadata(image)?.len();
        ensure!(
            bytes <= size,
            "{} ({bytes} bytes) does not fit {label} ({size} bytes); raise its size",
            image.display()
        );
    }
    print_plan(&plan, &disk);
    if !confirm(&plan)? {
        bail!("nothing written");
    }

    let plan_file = staging.join("plan.json");
    fs::write(&plan_file, serde_json::to_vec_pretty(&plan)?)?;
    let remote_plan = staged("plan.json");
    dev.push(&plan_file, &remote_plan)?;
    let applied: Applied = call(dev, &["apply", "--plan", &remote_plan])?;
    for action in &plan.actions {
        ensure!(
            applied
                .partitions
                .iter()
                .any(|p| p.label == action.label
                    && p.partuuid.eq_ignore_ascii_case(&action.partuuid)),
            "the phone did not create {} as planned",
            action.label
        );
    }
    println!("partitions created: {:?}", applied.partitions);

    for (label, image) in [
        (LABEL_VENDOR, &inputs.vendor),
        (LABEL_SYSTEM, &inputs.system),
    ] {
        stream_image(dev, label, image, staging)?;
    }

    let root = plan.action(LABEL_SYSTEM).context("plan lacks loi_system")?;
    let entry = M1n1BootEntry::default_lineage_24(
        board.board_id,
        board.dtb_name,
        &root.partuuid,
        &inputs.kernel_release,
    );
    let tar = staging.join("boot.tar");
    write_boot_tar(&tar, &entry, inputs)?;
    let remote_tar = staged("boot.tar");
    dev.push(&tar, &remote_tar)?;
    let sha = sha256_file(&tar)?;
    let boot: BootFiles = call(
        dev,
        &[
            "boot-files",
            "--sha256",
            &sha,
            "--default",
            &entry.default_pattern(),
            &remote_tar,
        ],
    )?;
    println!(
        "boot entry {} on {} ({})",
        entry.entry_filename(),
        boot.node,
        boot.default.unwrap_or_default()
    );
    println!(
        "Installed. Start it with `loi launch --board {}`.",
        board.board_id
    );
    Ok(Installed {
        entry,
        partitions: applied.partitions,
    })
}

fn print_plan(plan: &PartitionPlan, disk: &DiskSnapshot) {
    println!("{} (table {}):", plan.device_path, disk.table_fingerprint);
    for p in &disk.partitions {
        println!(
            "  keep   #{:<3} {:<14} {}..{}",
            p.index, p.label, p.start_lba, p.end_lba
        );
    }
    if let Some(index) = plan.reuse_existing_xbootldr {
        println!("  reuse  #{index:<3} XBOOTLDR (boot entries are added beside the others)");
    }
    for a in &plan.actions {
        println!(
            "  create      {:<14} {}..{} {:>7} MiB  {}",
            a.label,
            a.start_lba,
            a.end_lba,
            a.size_bytes >> 20,
            a.partuuid
        );
    }
}

fn sha256_file(path: &Path) -> Result<String> {
    let mut hasher = Sha256::new();
    io::copy(&mut File::open(path)?, &mut hasher)?;
    Ok(hex::encode(hasher.finalize()))
}

/// Fills `buf` from `r` unless the input ends first; returns the bytes read.
fn read_full(r: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..])? {
            0 => break,
            k => n += k,
        }
    }
    Ok(n)
}

fn check_written(w: &Written, label: &str, offset: u64, bytes: u64) -> Result<()> {
    ensure!(
        w.label == label && w.offset == offset && w.bytes == bytes,
        "the phone wrote {w:?}, expected {bytes} bytes at {offset} of {label}"
    );
    Ok(())
}

fn zero_run(dev: &mut dyn Device, label: &str, start: u64, end: u64) -> Result<()> {
    let (offset, bytes) = (start.to_string(), (end - start).to_string());
    let w: Written = call(
        dev,
        &[
            "zero", "--label", label, "--offset", &offset, "--bytes", &bytes,
        ],
    )?;
    check_written(&w, label, start, end - start)
}

/// Writes a raw image to the start of `label`, chunk by chunk.
fn stream_image(dev: &mut dyn Device, label: &str, image: &Path, staging: &Path) -> Result<()> {
    let total = fs::metadata(image)?.len();
    let mut file = File::open(image)?;
    let mut buf = vec![0u8; CHUNK_BYTES as usize];
    let chunk_file = staging.join("chunk.bin");
    let remote = staged("chunk.bin");
    let (mut offset, mut zeros_from): (u64, Option<u64>) = (0, None);
    let started = Instant::now();
    loop {
        let n = read_full(&mut file, &mut buf)?;
        if n == 0 {
            break;
        }
        let chunk = &buf[..n];
        if chunk.iter().all(|b| *b == 0) {
            zeros_from.get_or_insert(offset);
        } else {
            if let Some(start) = zeros_from.take() {
                zero_run(dev, label, start, offset)?;
            }
            fs::write(&chunk_file, chunk)?;
            let sha = hex::encode(Sha256::digest(chunk));
            dev.push(&chunk_file, &remote)?;
            let at = offset.to_string();
            let w: Written = call(
                dev,
                &[
                    "write", "--label", label, "--offset", &at, "--sha256", &sha, &remote,
                ],
            )?;
            check_written(&w, label, offset, n as u64)?;
            ensure!(
                w.sha256 == sha,
                "{label} at {offset}: phone read back {}",
                w.sha256
            );
        }
        offset += n as u64;
        eprint!(
            "\r{label}: {} / {} MiB ({:.0?})",
            offset >> 20,
            total >> 20,
            started.elapsed()
        );
    }
    if let Some(start) = zeros_from {
        zero_run(dev, label, start, offset)?;
    }
    eprintln!();
    ensure!(
        offset == total,
        "{} changed while it was written",
        image.display()
    );
    Ok(())
}

/// The XBOOTLDR files of one install, at the paths the entry names.
fn write_boot_tar(path: &Path, entry: &M1n1BootEntry, inputs: &Inputs) -> Result<()> {
    let mut tar = tar::Builder::new(File::create(path)?);
    tar.mode(tar::HeaderMode::Deterministic);
    let conf = render_boot_cfg(entry);
    let mut header = tar::Header::new_gnu();
    header.set_size(conf.len() as u64);
    header.set_mode(0o644);
    tar.append_data(
        &mut header,
        entry.entry_filename().trim_start_matches('/'),
        conf.as_bytes(),
    )?;
    for (name, src) in [
        (&entry.kernel, &inputs.linux),
        (&entry.initrd, &inputs.initrd),
        (&entry.devicetree, &inputs.dtb),
    ] {
        tar.append_path_with_name(src, name.trim_start_matches('/'))?;
    }
    tar.finish()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use loi_core::{APFS_PARTITION_TYPE_GUID, DiskPartition};

    fn disk() -> DiskSnapshot {
        let block = 4096u64;
        let total = (64u64 << 30) / block;
        DiskSnapshot {
            device_path: "/dev/nvme0n1".into(),
            block_size: block,
            total_lbas: total,
            first_usable_lba: 6,
            last_usable_lba: total - 6,
            table_fingerprint: "sha256:test".into(),
            partitions: vec![DiskPartition {
                index: 1,
                label: "Container".into(),
                type_guid: APFS_PARTITION_TYPE_GUID.into(),
                start_lba: 6,
                end_lba: (40u64 << 30) / block,
                partuuid: None,
            }],
        }
    }

    #[test]
    fn simulated_install_writes_data_chunks_and_zero_runs() {
        let tmp = tempfile::tempdir().unwrap();
        let mk = |name: &str, data: &[u8]| {
            let p = tmp.path().join(name);
            fs::write(&p, data).unwrap();
            p
        };
        let chunk = CHUNK_BYTES as usize;
        // data, zeros, zeros, data tail: two writes and one coalesced zero run.
        let mut system = vec![0u8; 3 * chunk + 4096];
        system[0] = 1;
        system[3 * chunk] = 2;
        let board = AppleBoard::lookup("d22").unwrap();
        let inputs = Inputs {
            system: mk("system.img", &system),
            vendor: mk("vendor.img", &[7u8; 8192]),
            linux: mk("linux", b"kernel"),
            initrd: mk("initrd", b"initrd"),
            dtb: mk("t8015-d22.dtb", b"dtb"),
            kernel_release: "7.3.0-rc1+".into(),
        };
        let mut dev = Simulated::new(disk());
        let installed = install(
            &mut dev,
            &board,
            &inputs,
            &PartitionPlanRequest::default(),
            tmp.path(),
            &|_| Ok(true),
        )
        .unwrap();

        let system_cmds: Vec<_> = dev
            .commands
            .iter()
            .filter(|c| c.contains("--label loi_system"))
            .collect();
        assert_eq!(system_cmds.len(), 3, "{system_cmds:#?}");
        assert!(system_cmds[1].contains(&format!(
            "zero --label loi_system --offset {chunk} --bytes {}",
            2 * chunk
        )));
        assert!(
            dev.commands
                .iter()
                .any(|c| c.starts_with("orchard exec -- loi-agent apply"))
        );
        assert!(dev.commands.last().unwrap().contains("boot-files"));
        assert_eq!(installed.partitions.len(), 4);
        let root = installed
            .partitions
            .iter()
            .find(|p| p.label == LABEL_SYSTEM)
            .unwrap();
        assert!(
            render_boot_cfg(&installed.entry).contains(&format!("root=PARTUUID={}", root.partuuid))
        );

        let mut names: Vec<String> =
            tar::Archive::new(File::open(tmp.path().join("boot.tar")).unwrap())
                .entries()
                .unwrap()
                .map(|e| e.unwrap().path().unwrap().to_string_lossy().into_owned())
                .collect();
        names.sort();
        let token = &installed.entry.token;
        assert_eq!(
            names,
            [
                format!("{token}/7.3.0-rc1+/initrd"),
                format!("{token}/7.3.0-rc1+/linux"),
                format!("{token}/7.3.0-rc1+/t8015-d22.dtb"),
                format!("loader/entries/{token}-7.3.0-rc1+.conf"),
            ]
        );
    }

    #[test]
    fn refuses_images_larger_than_their_partition() {
        let tmp = tempfile::tempdir().unwrap();
        let big = tmp.path().join("vendor.img");
        File::create(&big).unwrap().set_len(2 << 30).unwrap();
        let small = tmp.path().join("x");
        fs::write(&small, b"x").unwrap();
        let inputs = Inputs {
            system: small.clone(),
            vendor: big,
            linux: small.clone(),
            initrd: small.clone(),
            dtb: small,
            kernel_release: "v".into(),
        };
        let mut dev = Simulated::new(disk());
        let err = install(
            &mut dev,
            &AppleBoard::lookup("d22").unwrap(),
            &inputs,
            &PartitionPlanRequest::default(),
            tmp.path(),
            &|_| Ok(true),
        )
        .unwrap_err();
        assert!(err.to_string().contains("does not fit loi_vendor"), "{err}");
        assert!(!dev.commands.iter().any(|c| c.contains("apply")));
    }
}

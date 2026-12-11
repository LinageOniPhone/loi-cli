//! `loi build`: drive every component build of a LinageOniPhone workspace
//! (the `loi-workspace` repo with each component as a git submodule).
//!
//! Each component keeps its own tool (`loi-kbuild`, `loi-vendor-pack`) and
//! `loi` only orchestrates them, so no build logic lives in two places.
//! Independent jobs run in parallel: the kernel build, one firmware -> vendor
//! chain per board, the RAM recovery for `loi install`, and the LineageOS 24
//! source build. Once those finish, each
//! board's flashable images (LineageOS system, or a GSI, over the LineageOS
//! vendor) and boot files (kernel, DTB, Android initrd) are assembled, also in
//! parallel.
//! Every job logs to `out/logs/<job>.log`.

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::Instant;

use anyhow::{Context, Result, bail, ensure};
use clap::ValueEnum;
use loi_boot::ramdisk::{VendorRamdisk, generic_ramdisk, initrd};
use loi_core::AppleBoard;
use loi_ipsw::{orchard_command, prepare_orchard_firmware};

use crate::lineage::{LineageBuild, LineageConfig, Project, asahi_gpu_build};
use serde::Deserialize;

pub const MANIFEST: &str = "loi-workspace.toml";

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Step {
    /// Image.gz, board DTBs and modules (loi-kbuild)
    Kernel,
    /// Verified private IPSW firmware per board (Orchard recipe)
    Firmware,
    /// Staged /vendor tree per board (loi-vendor-pack)
    Vendor,
    /// RAM recovery with loi-agent for `loi install` (an Orchard payload)
    Recovery,
    /// LineageOS 24 source build: system, vendor and ramdisk images per board
    Lineage,
    /// Raw system.img (LineageOS, or --gsi) and vendor.img per board, ready to flash
    Images,
    /// Boot partition files per board: linux, DTB, initrd (generic + vendor ramdisk)
    Boot,
}

const ALL_STEPS: [Step; 7] = [
    Step::Kernel,
    Step::Firmware,
    Step::Vendor,
    Step::Recovery,
    Step::Lineage,
    Step::Images,
    Step::Boot,
];
/// Board-independent fstab shared by first-stage init and /vendor.
const FSTAB: &str = "etc/fstab.apple_a11";
/// Orchard RAM payload of the loi recovery, under `out/`.
pub(crate) const RECOVERY_PAYLOAD: &str = "recovery/payload";
/// Files of loi-cli's `recovery/` template copied into the payload.
const RECOVERY_TEMPLATE: [&str; 2] = ["init", "orchard.toml"];
/// The phone's Rust target: static, so the RAM recovery needs no libc.
const AGENT_TARGET: &str = "aarch64-unknown-linux-musl";
/// The kernel's `make kernelrelease`, kept beside the boot files.
pub(crate) const KERNEL_RELEASE: &str = "kernel.release";
/// The cargo target directory shared by every component, under the workspace root.
const TARGET_DIR: &str = "target";

#[derive(Debug, Deserialize)]
struct Manifest {
    components: Components,
    build: BuildDefaults,
    lineage: Option<LineageConfig>,
}

#[derive(Debug, Deserialize)]
struct Components {
    cli: PathBuf,
    kernel: PathBuf,
    vendor: PathBuf,
    device: PathBuf,
    orchard: PathBuf,
}

#[derive(Debug, Deserialize)]
struct BuildDefaults {
    out: PathBuf,
    boards: Vec<String>,
    /// Android `init_boot.img` (or bare ramdisk) providing first-stage init.
    #[serde(default)]
    generic_ramdisk: Option<PathBuf>,
}

pub struct BuildRequest {
    pub workspace: Option<PathBuf>,
    pub boards: Vec<String>,
    pub steps: Vec<Step>,
    pub jobs: Option<usize>,
    pub generic_ramdisk: Option<PathBuf>,
    /// Boot this GSI (any format loi-image unpacks) instead of LineageOS's system.img.
    pub gsi: Option<PathBuf>,
}

/// Paths resolved against the workspace root.
struct Workspace {
    cli: PathBuf,
    kernel: PathBuf,
    vendor: PathBuf,
    device: PathBuf,
    orchard: PathBuf,
    out: PathBuf,
    target: PathBuf,
    generic_ramdisk: Option<PathBuf>,
    gsi: Option<PathBuf>,
    lineage: Option<(LineageConfig, PathBuf)>,
}

impl Workspace {
    fn log(&self, job: &str) -> Result<File> {
        let dir = self.out.join("logs");
        fs::create_dir_all(&dir)?;
        Ok(File::create(dir.join(format!("{job}.log")))?)
    }

    fn tool(&self, name: &str) -> PathBuf {
        self.target.join("release").join(name)
    }
}

fn load(workspace: Option<PathBuf>) -> Result<(PathBuf, Manifest)> {
    let root = match workspace {
        Some(root) => root,
        None => find_root(&std::env::current_dir()?)?,
    };
    let root = root
        .canonicalize()
        .with_context(|| format!("workspace {} not found", root.display()))?;
    let manifest_path = root.join(MANIFEST);
    let manifest: Manifest = toml::from_str(
        &fs::read_to_string(&manifest_path)
            .with_context(|| format!("failed to read {}", manifest_path.display()))?,
    )
    .with_context(|| format!("failed to parse {}", manifest_path.display()))?;
    Ok((root, manifest))
}

/// What other commands (`loi install`, `loi clean`) need from a workspace.
pub(crate) struct Paths {
    pub out: PathBuf,
    pub orchard: PathBuf,
    pub target: PathBuf,
    pub boards: Vec<String>,
    pub lineage: Option<PathBuf>,
}

pub(crate) fn paths(workspace: Option<PathBuf>) -> Result<Paths> {
    let (root, manifest) = load(workspace)?;
    Ok(Paths {
        out: root.join(&manifest.build.out),
        orchard: root.join(&manifest.components.orchard),
        target: root.join(TARGET_DIR),
        boards: manifest.build.boards,
        lineage: manifest.lineage.map(|l| root.join(l.tree)),
    })
}

/// systemd user unit of `loi build --detach`.
const DETACHED_UNIT: &str = "loi-build";

/// Re-runs this `loi build` (same arguments, without `--detach`) as a systemd
/// user service: it survives the terminal, logs to out/logs/build.log, and if
/// memory runs out it is killed before the desktop session.
pub fn detach(workspace: Option<PathBuf>) -> Result<()> {
    let ws = paths(workspace)?;
    let logs = ws.out.join("logs");
    fs::create_dir_all(&logs)?;
    let log = logs.join("build.log");
    let args: Vec<String> = std::env::args()
        .skip(1)
        .filter(|a| a != "--detach")
        .collect();
    let mut cmd = Command::new("systemd-run");
    cmd.args(["--user", "--collect", "--unit", DETACHED_UNIT])
        .args(["-p", "OOMScoreAdjust=500"])
        .arg(format!(
            "--working-directory={}",
            std::env::current_dir()?.display()
        ))
        .arg(format!(
            "--property=StandardOutput=append:{}",
            log.display()
        ))
        .arg(format!("--property=StandardError=append:{}", log.display()))
        .arg(format!(
            "--setenv=PATH={}",
            std::env::var("PATH").unwrap_or_default()
        ))
        .arg(std::env::current_exe()?)
        .args(&args);
    exec(&mut cmd, None)
        .context("systemd-run (loi build --detach needs a systemd user session)")?;
    println!(
        "loi build runs as {DETACHED_UNIT}.service; log: {}\n  status: systemctl --user status {DETACHED_UNIT}\n  stop:   systemctl --user stop {DETACHED_UNIT}",
        log.display()
    );
    Ok(())
}

/// PID of the running `loi build`, under out/.
const LOCK: &str = ".loi-build.pid";

/// The `loi build` currently running in this workspace, if any.
pub(crate) fn running_build(out: &Path) -> Option<u32> {
    let pid: u32 = fs::read_to_string(out.join(LOCK))
        .ok()?
        .trim()
        .parse()
        .ok()?;
    let alive = Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    (alive && pid != std::process::id()).then_some(pid)
}

/// Held while `loi build` runs, so two builds (or a clean) don't share out/.
struct BuildLock(PathBuf);

impl BuildLock {
    fn acquire(out: &Path) -> Result<Self> {
        if let Some(pid) = running_build(out) {
            bail!("another loi build (pid {pid}) is running in this workspace");
        }
        fs::create_dir_all(out)?;
        let path = out.join(LOCK);
        fs::write(&path, std::process::id().to_string())?;
        Ok(Self(path))
    }
}

impl Drop for BuildLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

pub fn run(req: BuildRequest) -> Result<()> {
    let (root, manifest) = load(req.workspace)?;
    let ws = Workspace {
        cli: root.join(&manifest.components.cli),
        kernel: root.join(&manifest.components.kernel),
        vendor: root.join(&manifest.components.vendor),
        device: root.join(&manifest.components.device),
        orchard: root.join(&manifest.components.orchard),
        out: root.join(&manifest.build.out),
        // One target dir for every component so shared crates compile once.
        target: root.join(TARGET_DIR),
        generic_ramdisk: req
            .generic_ramdisk
            .or_else(|| manifest.build.generic_ramdisk.map(|p| root.join(p))),
        gsi: req.gsi,
        lineage: manifest.lineage.map(|cfg| {
            let tree = root.join(&cfg.tree);
            (cfg, tree)
        }),
    };
    let boards: Vec<AppleBoard> = if req.boards.is_empty() {
        &manifest.build.boards
    } else {
        &req.boards
    }
    .iter()
    .map(|b| AppleBoard::lookup(b).map_err(anyhow::Error::from))
    .collect::<Result<_>>()?;
    let req_steps_explicit = !req.steps.is_empty();
    let steps = if req.steps.is_empty() {
        ALL_STEPS.to_vec()
    } else {
        req.steps
    };
    let jobs = req
        .jobs
        .unwrap_or_else(|| thread::available_parallelism().map_or(1, usize::from));
    let want = |s| steps.contains(&s);
    if want(Step::Lineage) && ws.lineage.is_none() {
        if req_steps_explicit {
            bail!("--only lineage needs a [lineage] section in {MANIFEST}");
        }
        println!("skipping lineage: no [lineage] section in {MANIFEST}");
    }

    for (step, dir) in [(Step::Kernel, &ws.kernel), (Step::Vendor, &ws.vendor)] {
        if want(step) {
            ensure!(
                dir.join("Cargo.toml").is_file(),
                "{} is empty; run `git submodule update --init`",
                dir.display()
            );
        }
    }
    if want(Step::Kernel) {
        cargo_build(&ws, &ws.kernel)?;
    }
    if want(Step::Vendor) {
        cargo_build(&ws, &ws.vendor)?;
    }

    let _lock = BuildLock::acquire(&ws.out)?;
    let started = Instant::now();
    let mut jobs_run: Vec<Job> = Vec::new();
    if want(Step::Kernel) {
        jobs_run.push(("kernel".into(), Box::new(|| kernel(&ws, jobs))));
    }
    if want(Step::Firmware) || want(Step::Vendor) {
        for board in &boards {
            let (ws, steps) = (&ws, &steps);
            jobs_run.push((
                board.board_id.into(),
                Box::new(move || board_chain(ws, board, steps)),
            ));
        }
    }
    if want(Step::Recovery) {
        // One payload serves every board of the platform (all T8015 here).
        let (ws, board) = (&ws, &boards[0]);
        jobs_run.push(("recovery".into(), Box::new(move || recovery(ws, board))));
    }
    if want(Step::Lineage)
        && let Some((config, tree)) = &ws.lineage
    {
        let build = LineageBuild {
            config,
            tree: tree.clone(),
            projects: [
                Project {
                    name: "loi-device-d22",
                    path: "device/apple/d22",
                    checkout: &ws.device,
                },
                Project {
                    name: "loi-vendor-a11",
                    path: "vendor/apple/a11",
                    checkout: &ws.vendor,
                },
            ],
            boards: &boards,
            jobs,
            out: &ws.out,
            log: ws.log("lineage")?,
        };
        jobs_run.push(("lineage".into(), Box::new(move || build.run())));
    }
    let mut results = parallel(jobs_run);
    if !results.iter().all(|(_, r)| r.is_ok()) {
        println!("skipping images/boot: an earlier job failed");
    } else {
        let mut later: Vec<Job> = Vec::new();
        for board in &boards {
            let ws = &ws;
            if want(Step::Images) {
                later.push((
                    format!("{}-images", board.board_id),
                    Box::new(move || images(ws, board)),
                ));
            }
            if want(Step::Boot) {
                later.push((
                    format!("{}-boot", board.board_id),
                    Box::new(move || boot(ws, board)),
                ));
            }
        }
        results.extend(parallel(later));
    }
    let mut failed = 0;
    for (name, result) in &results {
        match result {
            Ok(()) => println!("ok     {name}"),
            Err(e) => {
                failed += 1;
                println!("FAILED {name}: {e:#}");
            }
        }
    }
    println!(
        "{} job(s) in {:.0?}; outputs in {}, logs in {}",
        results.len(),
        started.elapsed(),
        ws.out.display(),
        ws.out.join("logs").display()
    );
    ensure!(failed == 0, "{failed} build job(s) failed");
    Ok(())
}

type Job<'a> = (String, Box<dyn FnOnce() -> Result<()> + Send + 'a>);

/// Runs every job on its own thread and returns their results in order.
fn parallel(jobs: Vec<Job<'_>>) -> Vec<(String, Result<()>)> {
    thread::scope(|s| {
        let handles: Vec<_> = jobs
            .into_iter()
            .map(|(name, job)| (name, s.spawn(job)))
            .collect();
        handles
            .into_iter()
            .map(|(name, h)| {
                let result = h
                    .join()
                    .unwrap_or_else(|_| Err(anyhow::anyhow!("{name} job panicked")));
                (name, result)
            })
            .collect()
    })
}

fn find_root(start: &Path) -> Result<PathBuf> {
    start
        .ancestors()
        .find(|dir| dir.join(MANIFEST).is_file())
        .map(Path::to_path_buf)
        .with_context(|| format!("no {MANIFEST} above {}; pass --workspace", start.display()))
}

fn cargo_build(ws: &Workspace, component: &Path) -> Result<()> {
    exec(
        Command::new("cargo")
            .args(["build", "--release", "--locked", "--manifest-path"])
            .arg(component.join("Cargo.toml"))
            .env("CARGO_TARGET_DIR", &ws.target),
        None,
    )
}

fn kernel(ws: &Workspace, jobs: usize) -> Result<()> {
    exec(
        Command::new(ws.tool("loi-kbuild"))
            .arg("--repo")
            .arg(&ws.kernel)
            .arg("build")
            .arg("--source")
            .arg(ws.out.join("linux"))
            .arg("--out")
            .arg(ws.out.join("kernel"))
            .arg(format!("--jobs={jobs}")),
        Some(ws.log("kernel")?),
    )
}

/// loi-agent for the phone, staged into the recovery payload, built by Orchard
/// into `out/recovery/payload/out/<platform>/` (kernel, BusyBox, Dropbear,
/// sfdisk, m1n1 framing). `loi install` boots it with `orchard run`.
fn recovery(ws: &Workspace, board: &AppleBoard) -> Result<()> {
    let log = ws.log("recovery")?;
    exec(
        Command::new("cargo")
            .args([
                "build",
                "--release",
                "--locked",
                "-p",
                "loi-agent",
                "--target",
                AGENT_TARGET,
            ])
            .arg("--manifest-path")
            .arg(ws.cli.join("Cargo.toml"))
            .env("CARGO_TARGET_DIR", &ws.target)
            // rustc's self-contained musl and lld: no cross C toolchain needed.
            .env("CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER", "rust-lld"),
        Some(log.try_clone()?),
    )
    .with_context(|| format!("building loi-agent (needs `rustup target add {AGENT_TARGET}`)"))?;

    let payload = ws.out.join(RECOVERY_PAYLOAD);
    remove_if_present(&payload)?;
    let bin = payload.join("rootfs/usr/bin");
    fs::create_dir_all(&bin)?;
    for name in RECOVERY_TEMPLATE {
        fs::copy(ws.cli.join("recovery").join(name), payload.join(name))
            .with_context(|| format!("copying recovery/{name}"))?;
    }
    fs::copy(
        ws.target.join(AGENT_TARGET).join("release/loi-agent"),
        bin.join("loi-agent"),
    )?;
    exec(
        orchard_command(&ws.orchard)
            .args(["build", "--device", board.board_id])
            .arg(&payload),
        Some(log),
    )
    .context("orchard build of the recovery payload")
}

/// firmware -> vendor for one board; vendor stages the firmware just built.
fn board_chain(ws: &Workspace, board: &AppleBoard, steps: &[Step]) -> Result<()> {
    let dir = ws.out.join(board.board_id);
    let firmware = dir.join("firmware");
    if steps.contains(&Step::Firmware) {
        // prepare_orchard_firmware insists on a fresh directory.
        remove_if_present(&firmware)?;
        prepare_orchard_firmware(&ws.orchard, board, &firmware, None)
            .with_context(|| format!("firmware for {}", board.board_id))?;
    }
    if steps.contains(&Step::Vendor) {
        let vendor = dir.join("vendor");
        remove_if_present(&vendor)?;
        let mut cmd = Command::new(ws.tool("loi-vendor-pack"));
        cmd.arg("stage")
            .arg("--root")
            .arg(&ws.vendor)
            .arg("--output")
            .arg(&vendor);
        if firmware.is_dir() {
            cmd.arg("--firmware-bundle").arg(&firmware);
        }
        exec(
            &mut cmd,
            Some(ws.log(&format!("{}-vendor", board.board_id))?),
        )?;
    }
    Ok(())
}

/// Raw `system.img` and `vendor.img` for the loi_system / loi_vendor partitions.
/// The vendor always comes from the LineageOS build; the system is LineageOS's
/// unless a GSI is given.
fn images(ws: &Workspace, board: &AppleBoard) -> Result<()> {
    let board_dir = ws.out.join(board.board_id);
    let lineage = board_dir.join("lineage");
    let dest = board_dir.join("images");
    remove_if_present(&dest)?;
    let vendor = lineage.join("vendor.img");
    ensure!(
        vendor.is_file(),
        "{} missing: the vendor image (HALs, SELinux policy, VINTF) comes from the LineageOS \
         build; run `loi build --only lineage`",
        vendor.display()
    );
    let system = ws.gsi.clone().unwrap_or_else(|| lineage.join("system.img"));
    for (src, name) in [(&system, "system.img"), (&vendor, "vendor.img")] {
        let layers = loi_image::materialize(src, &dest.join(name))
            .with_context(|| format!("unpacking {}", src.display()))?;
        println!(
            "{}: {name} <- {} ({layers:?})",
            board.board_id,
            src.display()
        );
    }
    Ok(())
}

/// Boot partition files for one board, laid out as Orchard's BLS entries
/// reference them (`linux`, `initrd`, `<dtb>`); `loi install` writes the entry.
fn boot(ws: &Workspace, board: &AppleBoard) -> Result<()> {
    let kernel = ws.out.join("kernel/artifacts");
    let board_dir = ws.out.join(board.board_id);
    let boot = board_dir.join("boot");
    fs::create_dir_all(&boot)?;

    let dtb = board.dtb_name;
    let audio = board_dir.join("audio");
    let firmware = board_dir.join("firmware/vendor/firmware");
    // Only d221 has confirmed speaker playback and microphone capture.
    // Rebuild against the current patched tree, retaining the stock artifact.
    let board_dtb = if board.board_id == "d221" {
        ensure!(
            firmware.is_dir(),
            "run loi build --only firmware before boot"
        );
        let scripts = ws.kernel.join("experiments/audio");
        exec(
            Command::new("sh")
                .arg(scripts.join("build-dtb.sh"))
                .arg(board.board_id)
                .arg(ws.out.join("linux"))
                .arg(&audio),
            None,
        )?;
        exec(
            Command::new("python3")
                .arg(scripts.join("prepare-firmware.py"))
                .arg(board.board_id)
                .arg("--orchard-data")
                .arg(&ws.orchard)
                .arg("--out")
                .arg(&audio),
            None,
        )?;
        for blob in ["cs42l75-clp.bin", "t8015-smartio.bin"] {
            fs::copy(
                audio.join("lib/firmware/apple").join(blob),
                firmware.join("apple").join(blob),
            )?;
        }
        audio.join("t8015-d221-audio.dtb")
    } else {
        kernel.join(dtb)
    };
    fs::copy(board_dtb, boot.join(dtb))?;
    for (src, dst) in [("Image.gz", "linux"), (KERNEL_RELEASE, KERNEL_RELEASE)] {
        fs::copy(kernel.join(src), boot.join(dst)).with_context(|| {
            format!(
                "{} missing; run `loi build --only kernel`",
                kernel.join(src).display()
            )
        })?;
    }

    let adb_debug_prop = ws.lineage.as_ref().and_then(|(_, lineage_dir)| {
        let p = lineage_dir
            .join("out/target/product")
            .join(board.board_id)
            .join("debug_ramdisk/adb_debug.prop");
        p.is_file().then_some(p)
    });
    let modules = kernel.join("ramdisk-modules");
    let module_load = if asahi_gpu_build()? {
        ensure!(
            modules.join("powervr.ko").is_file(),
            "missing Orchard powervr.ko"
        );
        let load = fs::read_to_string(modules.join("modules.load"))?;
        Some(load.replace("powervr-t8015.ko\n", "powervr.ko\n"))
    } else {
        None
    };
    let vendor = VendorRamdisk {
        fstab: &ws.vendor.join(FSTAB),
        modules: &modules,
        module_load: module_load.as_deref(),
        firmware: firmware.is_dir().then_some(firmware.as_path()),
        adb_debug_prop: adb_debug_prop.as_deref(),
    }
    .build()
    .context("building the vendor ramdisk")?;
    fs::write(boot.join("vendor-ramdisk.cpio.gz"), &vendor)?;

    // An explicit ramdisk wins (match it to the GSI's Android version); otherwise
    // use first-stage init from the LineageOS build.
    let lineage_ramdisk = board_dir.join("lineage/ramdisk.img");
    let generic_path = match &ws.generic_ramdisk {
        Some(path) => path.clone(),
        None if lineage_ramdisk.is_file() => lineage_ramdisk,
        None => {
            let old_initrd = boot.join("initrd");
            if old_initrd.is_file() {
                fs::remove_file(old_initrd)?;
            }
            println!(
                "{}: wrote vendor-ramdisk.cpio.gz only; build LineageOS (`--only lineage`) or pass \
                 --generic-ramdisk <init_boot.img> for a bootable initrd",
                board.board_id
            );
            return Ok(());
        }
    };
    let image = fs::read(&generic_path)
        .with_context(|| format!("failed to read {}", generic_path.display()))?;
    fs::write(
        boot.join("initrd"),
        initrd(generic_ramdisk(&image)?, &vendor),
    )?;
    Ok(())
}

fn remove_if_present(path: &Path) -> Result<()> {
    if path.symlink_metadata().is_ok() {
        fs::remove_dir_all(path).with_context(|| format!("failed to clear {}", path.display()))?;
    }
    Ok(())
}

/// Runs `cmd`, sending output to `log` when given (parallel jobs) or the terminal.
pub(crate) fn exec(cmd: &mut Command, log: Option<File>) -> Result<()> {
    if let Some(log) = log {
        cmd.stdout(log.try_clone()?).stderr(log);
    }
    let status = cmd
        .stdin(Stdio::null())
        .status()
        .with_context(|| format!("failed to start {}", cmd.get_program().to_string_lossy()))?;
    if !status.success() {
        bail!("{cmd:?} exited with {status}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_workspace_root_from_a_component_directory() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join(MANIFEST), "").unwrap();
        let nested = tmp.path().join("loi-cli/crates");
        fs::create_dir_all(&nested).unwrap();
        assert_eq!(find_root(&nested).unwrap(), tmp.path());
    }

    #[test]
    fn parses_workspace_manifest() {
        let m: Manifest = toml::from_str(
            r#"
            [components]
            cli = "loi-cli"
            kernel = "loi-kernel-apple"
            vendor = "loi-vendor-a11"
            device = "loi-device-d22"
            orchard = "orchard"
            [build]
            out = "out"
            boards = ["d22", "d221"]
            "#,
        )
        .unwrap();
        assert_eq!(m.components.kernel, Path::new("loi-kernel-apple"));
        assert_eq!(m.build.boards, ["d22", "d221"]);
    }
}

//! LineageOS 24 source build of the iPhone X products (`lineage_d22`, `lineage_d221`).
//!
//! The repo client gets a local manifest adding `loi-device-d22` and
//! `loi-vendor-a11` at the commits the workspace's submodules pin, so the
//! LineageOS build always matches the rest of `loi build`. Its `vendor.img`
//! (HAL services, compiled SELinux policy, VINTF) is what any GSI boots on.

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, ensure};
use loi_core::AppleBoard;
use serde::Deserialize;

/// Images collected from `out/target/product/<board>/`.
pub const IMAGES: [&str; 3] = ["system.img", "vendor.img", "ramdisk.img"];
const XDROID_MESA_REVISION: &str = "2a5ce37960a586b9232aea07f1bb5dfabd1a237e";
const ASAHI_MESA_REVISION: &str = "a87eade0973317ea23a4a55f7570c2c09b953e95";

pub(crate) fn asahi_gpu_build() -> Result<bool> {
    match std::env::var("LOI_A11_GPU") {
        Ok(value) if value == "asahi" => Ok(true),
        Ok(value) if value == "xdroid" => Ok(false),
        Err(std::env::VarError::NotPresent) => Ok(false),
        _ => anyhow::bail!("LOI_A11_GPU must be xdroid or asahi"),
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LineageConfig {
    /// repo client, relative to the workspace (created on first build).
    pub tree: PathBuf,
    pub manifest: String,
    pub branch: String,
    /// TARGET_RELEASE of the branch (lineage-24.0: `cp2a`).
    pub release: String,
    pub variant: String,
    /// Git base URL of the LinageOniPhone repositories.
    pub remote: String,
}

/// One of our repositories placed into the LineageOS tree.
pub struct Project<'a> {
    pub name: &'a str,
    pub path: &'a str,
    pub checkout: &'a Path,
}

fn render_manifest(remote: &str, projects: &[(&str, &str, String)], asahi: bool) -> String {
    let mut xml = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!-- Written by `loi build`: the iPhone X device and vendor trees at the workspace's pins. -->\n<manifest>\n",
    );
    xml.push_str(&format!("  <remote name=\"loi\" fetch=\"{remote}\" />\n"));
    for (name, path, revision) in projects {
        xml.push_str(&format!(
            "  <project name=\"{name}\" path=\"{path}\" remote=\"loi\" revision=\"{revision}\" upstream=\"main\" dest-branch=\"main\" />\n"
        ));
    }
    let (revision, branch) = if asahi {
        (ASAHI_MESA_REVISION, "main")
    } else {
        (XDROID_MESA_REVISION, "xdroid-lineage-24.0")
    };
    xml.push_str(&format!(
        "  <project name=\"loi-mesa-a11\" path=\"external/mesa\" remote=\"loi\" revision=\"{revision}\" upstream=\"{branch}\" dest-branch=\"{branch}\" />\n"
    ));
    xml.push_str(
        "  <remote name=\"loi-lineageos\" fetch=\"https://github.com/LineageOS/\" />\n\
         \x20 <project name=\"android_hardware_linaro_libpm\" path=\"hardware/linaro/libpm\" remote=\"loi-lineageos\" revision=\"d062161c81d3d2b61b27425c2e39c728eab7f9f0\" upstream=\"lineage-24.0\" />\n",
    );
    xml.push_str("</manifest>\n");
    xml
}

/// The branch the manifest repository's HEAD points at: LineageOS moves it to
/// each new major release, so it names the newest one.
pub fn default_branch(ls_remote_symref: &str) -> Option<&str> {
    ls_remote_symref.lines().find_map(|l| {
        let rest = l.strip_prefix("ref: refs/heads/")?;
        let (branch, name) = rest.split_once('\t')?;
        (name.trim() == "HEAD").then_some(branch)
    })
}

/// Warns when `[lineage].branch` is not LineageOS's current release. Offline
/// or unreachable, it says nothing: the build itself will report the problem.
fn check_latest(cfg: &LineageConfig) {
    let Ok(out) = Command::new("git")
        .args(["ls-remote", "--symref", &cfg.manifest, "HEAD"])
        .output()
    else {
        return;
    };
    let text = String::from_utf8_lossy(&out.stdout);
    match default_branch(&text) {
        Some(latest) if latest != cfg.branch => println!(
            "warning: LineageOS's current release is {latest}, but [lineage].branch is {}; \
             update loi-workspace.toml (and TARGET_RELEASE) to build the latest",
            cfg.branch
        ),
        Some(latest) => println!("lineage: {latest} is LineageOS's current release"),
        None => {}
    }
}

fn head(checkout: &Path) -> Result<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(checkout)
        .args(["rev-parse", "HEAD"])
        .output()
        .context("failed to run git")?;
    ensure!(
        out.status.success(),
        "{} is not a git checkout",
        checkout.display()
    );
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

pub struct LineageBuild<'a> {
    pub config: &'a LineageConfig,
    pub tree: PathBuf,
    pub projects: [Project<'a>; 2],
    pub boards: &'a [AppleBoard],
    pub jobs: usize,
    /// Per-board image destination: `<out>/<board>/lineage/`.
    pub out: &'a Path,
    pub log: File,
}

impl LineageBuild<'_> {
    pub fn run(self) -> Result<()> {
        which::which("repo").context(
            "`repo` is not on PATH; install it (https://source.android.com/docs/setup/download)",
        )?;
        let cfg = self.config;
        check_latest(cfg);
        fs::create_dir_all(&self.tree)?;
        if !self.tree.join(".repo").is_dir() {
            self.sh(&format!(
                "repo init -u {} -b {} --depth=1 --git-lfs --no-clone-bundle",
                cfg.manifest, cfg.branch
            ))?;
        }

        let pins = self
            .projects
            .iter()
            .map(|p| Ok((p.name, p.path, head(p.checkout)?)))
            .collect::<Result<Vec<_>>>()?;
        let manifests = self.tree.join(".repo/local_manifests");
        fs::create_dir_all(&manifests)?;
        fs::write(
            manifests.join("loi.xml"),
            render_manifest(&cfg.remote, &pins, asahi_gpu_build()?),
        )?;

        self.sh(&format!(
            "repo sync -c -j{} --no-tags --no-clone-bundle --optimized-fetch --force-sync",
            self.jobs
        ))?;
        self.sh(&patch_script())?;
        for board in self.boards {
            let id = board.board_id;
            let fw_src = self.out.join(id).join("firmware/vendor/firmware");
            if fw_src.is_dir() {
                let fw_dst = self.tree.join("vendor/apple/a11/firmware");
                if fw_dst.exists() {
                    fs::remove_dir_all(&fw_dst)?;
                }
                copy_dir_all(&fw_src, &fw_dst)?;
            }
            // One shared OUT_DIR: the second product reuses most of the first build.
            self.sh(&format!(
                "source build/envsetup.sh && lunch lineage_{id}-{}-{} && m -j{}",
                cfg.release, cfg.variant, self.jobs
            ))?;
            let product = self.tree.join("out/target/product").join(id);
            let dest = self.out.join(id).join("lineage");
            fs::create_dir_all(&dest)?;
            for image in IMAGES {
                fs::copy(product.join(image), dest.join(image))
                    .with_context(|| format!("LineageOS did not produce {id}/{image}"))?;
            }
        }
        Ok(())
    }

    fn sh(&self, script: &str) -> Result<()> {
        crate::build::exec(
            Command::new("bash")
                .arg("-c")
                .arg(script)
                .current_dir(&self.tree),
            Some(self.log.try_clone()?),
        )
    }
}

const MINIGBM_PATCHES: [&str; 3] = [
    "0001-minigbm-add-simpledrm-dumb-driver.patch",
    "0004-minigbm-drop-drm-master-and-apple-h10p.patch",
    "0009-minigbm-dumb-camera-preview-formats.patch",
];

const DRM_HWC_PATCHES: [&str; 3] = [
    "0002-drm_hwcomposer-pass-client-target-damage.patch",
    "0003-drm_hwcomposer-fast-sw2d-compositor.patch",
    "0005-drm_hwcomposer-skip-missing-card-nodes.patch",
];

const HW_INTERFACES_PATCHES: [&str; 3] = [
    "0006-audio-preserve-explicit-mic-address.patch",
    "0007-audio-taptic-vibrator.patch",
    "0008-camera-external-nv12-rgba-torch.patch",
];

fn patch_script() -> String {
    let mut s = String::from("patches=$PWD/vendor/apple/a11/patches\n");
    // 0004 sits on top of 0001 in drv.c and cros_gralloc_driver.cc, so skip 0001
    // when 0004 is already reverse-applicable.
    s.push_str(&format!(
        "(cd external/minigbm && (\n\
           git apply --reverse --check --quiet \"$patches/{p0004}\" || {{\n\
             (git apply --reverse --check --quiet \"$patches/{p0001}\" || git apply \"$patches/{p0001}\") &&\n\
             git apply \"$patches/{p0004}\"\n\
           }}\n\
         ) && (\n\
           git apply --reverse --check --quiet \"$patches/{p0009}\" || git apply \"$patches/{p0009}\"\n\
         )) || exit 1\n",
        p0001 = MINIGBM_PATCHES[0],
        p0004 = MINIGBM_PATCHES[1],
        p0009 = MINIGBM_PATCHES[2],
    ));
    for (dir, patches) in [
        ("external/drm_hwcomposer", &DRM_HWC_PATCHES[..]),
        ("hardware/interfaces", &HW_INTERFACES_PATCHES[..]),
    ] {
        s.push_str(&format!(
            "(cd {dir} && for patch in {list}; do\n\
               git apply --reverse --check --quiet \"$patches/$patch\" || git apply \"$patches/$patch\" || exit 1\n\
             done) || exit 1\n",
            list = patches.join(" "),
        ));
    }
    s
}

fn copy_dir_all(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let dst_path = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_all(&entry.path(), &dst_path)?;
        } else {
            fs::copy(entry.path(), &dst_path)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_default_branch_from_ls_remote() {
        let out = "ref: refs/heads/lineage-24.0\tHEAD\n4843590fdd7a\tHEAD\n";
        assert_eq!(default_branch(out), Some("lineage-24.0"));
        assert_eq!(default_branch("4843590fdd7a\tHEAD\n"), None);
    }

    #[test]
    fn patch_script_covers_all_vendor_patches() {
        let script = patch_script();
        for patch in MINIGBM_PATCHES
            .iter()
            .chain(DRM_HWC_PATCHES.iter())
            .chain(HW_INTERFACES_PATCHES.iter())
        {
            assert!(script.contains(patch), "missing {patch} in patch_script");
        }
    }

    #[test]
    fn local_manifest_pins_workspace_commits() {
        let xml = render_manifest(
            "https://github.com/LinageOniPhone/",
            &[("loi-device-d22", "device/apple/d22", "abc123".into())],
            false,
        );
        assert!(
            xml.contains(r#"<remote name="loi" fetch="https://github.com/LinageOniPhone/" />"#)
        );
        assert!(xml.contains(
            r#"<project name="loi-device-d22" path="device/apple/d22" remote="loi" revision="abc123" upstream="main""#
        ));
        assert!(xml.trim_end().ends_with("</manifest>"));
        assert!(xml.contains(r#"path="external/mesa""#));
        assert!(xml.contains(XDROID_MESA_REVISION));
        assert!(render_manifest("https://example.org/", &[], true).contains(ASAHI_MESA_REVISION));
    }
}

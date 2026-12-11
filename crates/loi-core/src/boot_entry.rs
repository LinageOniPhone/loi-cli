use serde::{Deserialize, Serialize};

// Keep this in sync with CONFIG_CMA_SIZE_MBYTES in loi-kernel-apple.
const A11_CMA_BOOTARG: &str = "cma=512M";

/// Backfill the display CMA default for installs created before it was recorded.
pub fn apply_a11_cma_default(cmdline: &mut Vec<String>) {
    if !cmdline.iter().any(|arg| arg.starts_with("cma=")) {
        cmdline.push(A11_CMA_BOOTARG.into());
    }
}

/// Orchard Boot Contract / BLS Type #1 entry read directly by OrchardLinux/m1n1
/// (`/loader/entries/<token>-<version>.conf` on the FAT32 XBOOTLDR partition).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct M1n1BootEntry {
    pub token: String,
    pub title: String,
    pub version: String,
    pub sort_key: String,
    pub architecture: String,
    pub kernel: String,
    pub initrd: String,
    pub devicetree: String,
    pub cmdline: Vec<String>,
}

impl M1n1BootEntry {
    pub fn default_lineage_24(
        board_id: &str,
        dtb_name: &str,
        root_partuuid: &str,
        kernel_version: &str,
    ) -> Self {
        let short_id: String = root_partuuid.chars().take(8).collect();
        let token = format!("lineage24-{short_id}");
        let base_dir = format!("/{token}/{kernel_version}");
        Self {
            token,
            title: format!("Android (LineageOS 24 vendor) — iPhone X {board_id}"),
            version: kernel_version.into(),
            sort_key: "lineage24".into(),
            architecture: "aa64".into(),
            kernel: format!("{base_dir}/linux"),
            initrd: format!("{base_dir}/initrd"),
            devicetree: format!("{base_dir}/{dtb_name}"),
            cmdline: vec![
                format!("root=PARTUUID={root_partuuid}"),
                "ro".into(),
                "rootwait".into(),
                "init=/init".into(),
                "androidboot.hardware=apple_a11".into(),
                // First-stage init creates /dev/block/by-name/* for this controller
                // (t8015.dtsi: soc { nvme@259cc0000 }).
                "androidboot.boot_devices=soc/259cc0000.nvme".into(),
                format!("androidboot.product.model=iPhoneX-{board_id}"),
                "androidboot.selinux=permissive".into(),
                "androidboot.init_fatal_reboot_target=recovery".into(),
                "firmware_class.path=/vendor/firmware".into(),
                A11_CMA_BOOTARG.into(),
                "psi=1".into(),
                "console=ttySAC0,115200".into(),
            ],
        }
    }

    pub fn entry_filename(&self) -> String {
        format!("/loader/entries/{}-{}.conf", self.token, self.version)
    }

    /// Pattern for loader.conf's `default`: every version of this install.
    pub fn default_pattern(&self) -> String {
        format!("{}-*", self.token)
    }

    pub fn loader_conf_default(&self) -> String {
        format!("default {}\n", self.default_pattern())
    }
}

pub fn render_boot_cfg(entry: &M1n1BootEntry) -> String {
    format!(
        "title        {title}\nversion      {version}\nsort-key     {sort_key}\narchitecture {arch}\nlinux        {kernel}\ninitrd       {initrd}\ndevicetree   {dtb}\noptions      {opts}\n",
        title = entry.title,
        version = entry.version,
        sort_key = entry.sort_key,
        arch = entry.architecture,
        kernel = entry.kernel,
        initrd = entry.initrd,
        dtb = entry.devicetree,
        opts = entry.cmdline.join(" "),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_orchard_bls_entry_compatible_with_m1n1() {
        let entry = M1n1BootEntry::default_lineage_24(
            "d221",
            "t8015-d221.dtb",
            "4d6c1a2b-1111-2222-3333-444455556666",
            "6.18.2-loi-a11",
        );
        let rendered = render_boot_cfg(&entry);
        assert_eq!(
            entry.entry_filename(),
            "/loader/entries/lineage24-4d6c1a2b-6.18.2-loi-a11.conf"
        );
        assert_eq!(
            entry.loader_conf_default(),
            "default lineage24-4d6c1a2b-*\n"
        );
        assert!(rendered.contains("architecture aa64"));
        assert!(
            rendered.contains("devicetree   /lineage24-4d6c1a2b/6.18.2-loi-a11/t8015-d221.dtb")
        );
        assert!(rendered.contains("root=PARTUUID=4d6c1a2b-1111-2222-3333-444455556666"));
        assert!(rendered.contains("androidboot.hardware=apple_a11"));
        assert!(rendered.contains("androidboot.boot_devices=soc/259cc0000.nvme"));
        assert!(rendered.contains("cma=512M"));
    }

    #[test]
    fn adds_cma_default_to_legacy_entries_without_overriding_explicit_values() {
        let mut legacy = vec!["ro".into()];
        apply_a11_cma_default(&mut legacy);
        apply_a11_cma_default(&mut legacy);
        assert_eq!(legacy, ["ro", "cma=512M"]);
        let mut explicit = vec!["cma=640M".into()];
        apply_a11_cma_default(&mut explicit);
        assert_eq!(explicit, ["cma=640M"]);
    }
}

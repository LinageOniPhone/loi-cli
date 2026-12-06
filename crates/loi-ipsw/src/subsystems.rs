use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FirmwareSubsystem {
    Wifi,
    Bluetooth,
    Gpu,
    CpuPower,
    AudioMic,
    CameraIsp,
    Haptics,
    GpsBaseband,
    Touch,
    StorageNvme,
    VideoCodec,
    DeviceTree,
    KernelKext,
}

impl FirmwareSubsystem {
    pub fn vendor_subdir(self) -> &'static str {
        match self {
            Self::Wifi | Self::Bluetooth => "brcm",
            Self::Gpu | Self::CpuPower | Self::Touch => "apple",
            Self::AudioMic => "apple/audio",
            Self::CameraIsp => "apple/isp",
            Self::Haptics => "apple/haptics",
            Self::GpsBaseband => "apple/baseband-gnss",
            Self::StorageNvme => "apple/ans2",
            Self::VideoCodec => "apple/ave",
            Self::DeviceTree => "apple/devicetree",
            Self::KernelKext => "apple/kext-analysis",
        }
    }

    pub fn android_hal_target(self) -> &'static str {
        match self {
            Self::Wifi => "android.hardware.wifi (brcmfmac4357-pcie)",
            Self::Bluetooth => "android.hardware.bluetooth (hci_bcm)",
            Self::Gpu => "android.hardware.graphics.composer3 (gfx-t8015.bin / G10P RTBuddy)",
            Self::CpuPower => "android.hardware.power + sensors (pmp-t8015.bin + aop-t8015.bin)",
            Self::AudioMic => "android.hardware.audio.core",
            Self::CameraIsp => "android.hardware.camera.provider (H10ISP)",
            Self::Haptics => "android.hardware.vibrator (Taptic Engine)",
            Self::GpsBaseband => "android.hardware.gnss + radio (MDM9655 / XMM7480)",
            Self::Touch => "input/evdev (apple_hidspi_ts)",
            Self::StorageNvme => "linux nvme-apple",
            Self::VideoCodec => "android.hardware.media.c2 (apple-vxd / AVE)",
            Self::DeviceTree => "board hardware register & OPP map",
            Self::KernelKext => "kernelcache firmware sections (PMP, G10P GPU) & KEXT analysis",
        }
    }
}

#[derive(Debug, Clone)]
pub struct SubsystemRule {
    pub subsystem: FirmwareSubsystem,
    pub path_tokens: &'static [&'static str],
    pub extensions: &'static [&'static str],
}

/// Classification rules tuned to verified Apple A11 iPhone X (iOS 16.7.16 / 20H392) IPSW layouts
/// from OrchardLinux (`devices/d22/firmware.json`, `devices/d221/firmware.json`) plus additional
/// Android HAL bring-up subsystems (audio, camera ISP, haptics, baseband/GNSS, AVE video).
pub fn default_a11_rules() -> Vec<SubsystemRule> {
    vec![
        SubsystemRule {
            subsystem: FirmwareSubsystem::Wifi,
            path_tokens: &[
                "herculesk",
                "herculese",
                "c-4357",
                "applebcmwlan",
                "wifi",
                "brcm",
            ],
            extensions: &[
                ".trx",
                ".trxse",
                ".clmb",
                ".clm_blob",
                ".txcb",
                ".txcap_blob",
                ".txt",
                ".bin",
            ],
        },
        SubsystemRule {
            subsystem: FirmwareSubsystem::Bluetooth,
            path_tokens: &["bluetool", "bluetooth", "bcm.apple", "brcm"],
            extensions: &[".hcd", ".ptb", "bluetool"],
        },
        SubsystemRule {
            subsystem: FirmwareSubsystem::Touch,
            path_tokens: &["d22_multitouch", "d221_multitouch", "multitouch", "touch"],
            extensions: &[".im4p", ".bin", ".fw"],
        },
        SubsystemRule {
            subsystem: FirmwareSubsystem::Gpu,
            path_tokens: &["gfx-t8015", "g10p", "agx", "sgx", "gpu"],
            extensions: &[".im4p", ".bin", ".fw", ".plist"],
        },
        SubsystemRule {
            subsystem: FirmwareSubsystem::CpuPower,
            path_tokens: &[
                "aopfw-iphone10baop",
                "aop-t8015",
                "pmp-t8015",
                "aop",
                "pmp",
                "smc",
            ],
            extensions: &[".im4p", ".bin", ".fw"],
        },
        SubsystemRule {
            subsystem: FirmwareSubsystem::AudioMic,
            path_tokens: &[
                "audio", "calliope", "cirrus", "cs42", "cs35", "speaker", "mic", "leap",
            ],
            extensions: &[".im4p", ".bin", ".wmfw", ".dsp", ".plist"],
        },
        SubsystemRule {
            subsystem: FirmwareSubsystem::CameraIsp,
            path_tokens: &["isp", "camera", "adc", "jasper", "pearl", "h10isp"],
            extensions: &[".im4p", ".bin", ".fw", ".setfile"],
        },
        SubsystemRule {
            subsystem: FirmwareSubsystem::Haptics,
            path_tokens: &["haptic", "taptic", "actuat", "lra", "vib"],
            extensions: &[".bin", ".im4p", ".plist", ".ahap"],
        },
        SubsystemRule {
            subsystem: FirmwareSubsystem::GpsBaseband,
            path_tokens: &[
                "mav16", "ice17", "baseband", "bbfw", "gnss", "gps", "xmm", "mdm",
            ],
            extensions: &[".bbfw", ".mbn", ".fls", ".bin", ".im4p", ".plist"],
        },
        SubsystemRule {
            subsystem: FirmwareSubsystem::StorageNvme,
            path_tokens: &["ans2", "nvme", "storage"],
            extensions: &[".im4p", ".bin"],
        },
        SubsystemRule {
            subsystem: FirmwareSubsystem::VideoCodec,
            path_tokens: &["ave", "vxd", "video", "hevc"],
            extensions: &[".im4p", ".bin"],
        },
        SubsystemRule {
            subsystem: FirmwareSubsystem::DeviceTree,
            path_tokens: &["devicetree", "d22ap", "d221ap"],
            extensions: &[".im4p", ".dtb", ".json"],
        },
        SubsystemRule {
            subsystem: FirmwareSubsystem::KernelKext,
            path_tokens: &["kernelcache", "kext"],
            extensions: &[".release", ".im4p", ".txt", ".json"],
        },
    ]
}

pub fn classify_relative_path(rel_path: &str) -> Option<FirmwareSubsystem> {
    let lower = rel_path.to_ascii_lowercase();
    for rule in default_a11_rules() {
        let token_match = rule.path_tokens.iter().any(|tok| lower.contains(tok));
        let ext_match = rule.extensions.iter().any(|ext| lower.ends_with(ext));
        if token_match && ext_match {
            return Some(rule.subsystem);
        }
    }
    None
}

/// Maps Apple IPSW BCM4357 filenames to the exact Linux `brcmfmac` firmware names used by
/// OrchardLinux on iPhone X (`d22` = `herculese`, `d221` = `herculesk`).
pub fn linux_firmware_filename(filename: &str) -> String {
    for variant in ["herculesk", "herculese"] {
        for (apple_ext, linux_ext) in [("trx", "bin"), ("clmb", "clm_blob"), ("txcb", "txcap_blob")]
        {
            if filename == format!("{variant}.{apple_ext}") {
                return format!("brcmfmac4357-pcie.apple,{variant}.{linux_ext}");
            }
        }
        let nvram_prefix = format!("P-{variant}_M-GINS_V-");
        if let Some(rest) = filename.strip_prefix(&nvram_prefix)
            && filename.ends_with(".txt")
        {
            let suffix = rest.replace("__m-", "-");
            return format!("brcmfmac4357-pcie.apple,{variant}-GINS-{suffix}");
        }
    }
    filename.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_orchard_verified_iphone_x_firmware_paths() {
        assert_eq!(
            classify_relative_path(
                "System/Library/DriverExtensions/com.apple.DriverKit-AppleBCMWLAN.dext/Firmware/C-4357__s-B1/herculesk.trx"
            ),
            Some(FirmwareSubsystem::Wifi)
        );
        assert_eq!(
            classify_relative_path("Firmware/D221_Multitouch.im4p"),
            Some(FirmwareSubsystem::Touch)
        );
        assert_eq!(
            classify_relative_path("Firmware/AOP/aopfw-iphone10baop.im4p"),
            Some(FirmwareSubsystem::CpuPower)
        );
        assert_eq!(
            classify_relative_path("usr/sbin/BlueTool"),
            Some(FirmwareSubsystem::Bluetooth)
        );
        assert_eq!(
            classify_relative_path("Firmware/all_flash/DeviceTree.d221ap.im4p"),
            Some(FirmwareSubsystem::DeviceTree)
        );
        assert_eq!(
            classify_relative_path("Firmware/ICE17-1.00.00.Release.bbfw"),
            Some(FirmwareSubsystem::GpsBaseband)
        );
    }

    #[test]
    fn maps_apple_bcm4357_names_to_brcmfmac_names() {
        assert_eq!(
            linux_firmware_filename("herculesk.trx"),
            "brcmfmac4357-pcie.apple,herculesk.bin"
        );
        assert_eq!(
            linux_firmware_filename("P-herculesk_M-GINS_V-m__m-5.3.txt"),
            "brcmfmac4357-pcie.apple,herculesk-GINS-m-5.3.txt"
        );
        assert_eq!(
            linux_firmware_filename("P-herculese_M-GINS_V-u__m-6.1.txt"),
            "brcmfmac4357-pcie.apple,herculese-GINS-u-6.1.txt"
        );
    }
}

# loi-cli — LineageOS 24 / Android 17 GSI Boot & Installer for iPhone X

`loi-cli` is the Rust host CLI, `blacktop/ipsw` firmware extractor, USB tethered boot orchestrator, and recovery agent for **LinageOniPhone** — porting a Project Treble Android 17 / LineageOS 24 base and generic GSI boot path to Apple A11 hardware (**iPhone X `d22`/`iPhone10,3` and `d221`/`iPhone10,6`**).

## Architecture

`loi` builds everything and writes it to the phone. Booting the phone (DFU, checkm8, PongoOS, m1n1) and talking to it over USB is the job of Orchard's `orchard` command, which `loi` calls instead of reimplementing it.

```text
loi build    kernel ─┐  firmware→vendor (per board) ─┐  recovery ─┐  LineageOS 24 ─┐
                     └──────────────► images (LineageOS system or --gsi, LineageOS vendor)
                                      boot   (linux, DTB, initrd = first-stage init + vendor ramdisk)
loi install  orchard run out/recovery/payload      RAM-only Linux + loi-agent on the phone
             orchard exec -- loi-agent inspect     live GPT -> plan in free space (APFS untouched)
             orchard push plan.json; loi-agent apply   create loi_boot/vendor/system/userdata
             orchard push chunk; loi-agent write   vendor.img, system.img in 32 MiB chunks, read back
             orchard push boot.tar; loi-agent boot-files   BLS entry + linux/initrd/DTB on XBOOTLDR
loi launch   orchard launch                        DFU -> m1n1 -> default BLS entry -> Android
```

## Workspace Crates

| Crate | Purpose |
| --- | --- |
| `crates/loi-core` | Target board descriptors (`d22`/`d221`), release/index TOML manifests, GSI binary format inspector (Android Sparse, EROFS, ext4, XZ, Zstd), APFS-safe GPT partition planner, and `m1n1` boot entry writer |
| `crates/loi-ipsw` | Wrapper & pipeline for [`blacktop/ipsw`](https://github.com/blacktop/ipsw) to fetch the latest iPhone X IPSW, extract DeviceTree/kernelcache/KEXTs & rootfs firmware blobs, and package a private local `/vendor/firmware` bundle |
| `crates/loi-boot` | Android boot ramdisk: generic first-stage ramdisk from boot images v0–v4, vendor ramdisk (fstab, modules, firmware), initrd |
| `crates/loi-image` | System images from raw, Android sparse, xz, zstd or zip into raw filesystem images |
| `crates/loi-cli` | Main `loi` CLI binary (`build`, `install`, `launch`, `devices`, `ipsw`, `gsi`, `plan`, `boot-entry`) |
| `crates/loi-agent` | Static aarch64 agent in the RAM recovery: `inspect`, `apply` (GPT via sfdisk, FAT32, userdata wipe), `write`/`zero` (read back and verified), `boot-files` |

## Companion Repositories

- [`LinageOniPhone/loi-kernel-apple`](https://github.com/LinageOniPhone/loi-kernel-apple) — Android 17 / LineageOS 24 kernel config fragments, Apple A11 DTBs, and recovery initramfs
- [`LinageOniPhone/loi-vendor-a11`](https://github.com/LinageOniPhone/loi-vendor-a11) — Project Treble `vendor` partition, VINTF manifests, and mainline-Linux Android HAL bridges (GPU/CPU, Wi-Fi, BT, Audio/Mic, Camera, Haptics, GPS)
- [`LinageOniPhone/loi-device-d22`](https://github.com/LinageOniPhone/loi-device-d22) — LineageOS 24 (`android-17`) device tree & notch/display overlays for iPhone X (`d22`/`d221`)

## Building everything

`loi build` builds a [loi-workspace](https://github.com/LinageOniPhone/loi-workspace) checkout, which holds every component as a submodule. It runs the kernel build (`loi-kbuild`) at the same time as one firmware-then-vendor chain per board (`loi ipsw prepare`, then `loi-vendor-pack stage`). When those finish, it assembles each board's boot files: `linux` (Image.gz), the DTB, and an `initrd` made of Android's generic first-stage ramdisk followed by a vendor ramdisk (fstab, every kernel module with Android `modules.dep`/`modules.load`, and the board firmware). Every component's cargo build shares one `target/` directory.

```sh
loi build                                  # kernel + firmware + vendor, d22 and d221
loi build --only kernel --jobs 16
loi build --board d221 --only firmware --only vendor
loi build --only boot --generic-ramdisk ~/Downloads/init_boot.img
loi build --only images --only boot --gsi ~/Downloads/gsi.img.xz
loi build --only lineage --detach         # long builds: a systemd user service (loi-build) logging to out/logs/build.log
```

`--detach` reruns the same command as the `loi-build` systemd user service, so it outlives the terminal. If memory runs out, the build is killed before your desktop session. Check on it with `systemctl --user status loi-build` and stop it with `systemctl --user stop loi-build`.

The `lineage` step builds LineageOS 24 (`lineage_<board>-cp2a-userdebug`) in the repo client named in `[lineage]` of `loi-workspace.toml`, after adding the device and vendor trees at the workspace's pinned commits. `images` stages raw `system.img` and `vendor.img` for flashing. The system image is the LineageOS one, or a GSI given with `--gsi`; `loi-image` unpacks zip, xz, zstd and Android sparse layers in pure Rust. The vendor image always comes from the LineageOS build.

Outputs go to `out/kernel/artifacts/` and `out/<board>/{firmware,vendor,lineage,images,boot}/`, and each job logs to `out/logs/<job>.log`.

The generic ramdisk is Android's first-stage `init`. By default it is the LineageOS build's `ramdisk.img`. You can instead pass an `init_boot.img` (or `boot.img`) of the GSI's Android version; `loi` extracts the ramdisk from boot image headers v0–v4. Without it, `loi build` writes only `vendor-ramdisk.cpio.gz`.

## Quick Start

```sh
# Build & test the Rust workspace
cargo test --workspace

# List supported iPhone X models and subsystem bridge status
cargo run -p loi-cli -- devices

# Recommended: build the board's verified peripheral firmware with Orchard's recipe
# (needs the `orchard` command from OrchardLinux/tools on PATH and an orchard checkout).
# Every output is checked against the recipe's SHA-256 before anything is published;
# the bundle is private (0700) and must never be committed or redistributed.
cargo run -p loi-cli -- ipsw prepare --board d221 --orchard ../orchard --output ./out/firmware-d221

# Research only: pull the latest iPhone X IPSW via blacktop/ipsw and collect candidate blobs
cargo run -p loi-cli -- ipsw fetch --board d221 --output ./out/ipsw
cargo run -p loi-cli -- ipsw extract --ipsw ./out/ipsw/iPhone10,6_latest.ipsw --board d221 --output ./out/extracted
cargo run -p loi-cli -- ipsw bundle --extracted ./out/extracted --board d221 --output ./out/firmware-bundle

# Inspect a LineageOS 24 / Android 17 ARM64 GSI image
cargo run -p loi-cli -- gsi inspect ./lineage-24.0-arm64-bvN.img

# Simulate an install against a disk snapshot (`loi-agent inspect` output) and print every command
cargo run -p loi-cli -- install --board d221 --dry-run disk.json
```

## Cleaning up

```sh
loi clean -n                     # what the default clean frees: kernel objects, cargo target/, job logs
loi clean                        # do it
loi clean lineage-out            # LineageOS build output (next build is a full one)
loi clean --all                  # everything loi build makes again, except the LineageOS sources
loi clean lineage-source         # the LineageOS repo client too (re-sync is ~100 GB)
```

Sizes are what each path takes on disk. `loi build` holds a lock (`out/.loi-build.pid`) that makes `clean` refuse to run. On Linux, `clean` also skips any path a running process has open or works in, such as a LineageOS build started by hand.

## Installing

```sh
loi build --board d221                 # everything, including the recovery
loi install --board d221               # orchard asks before booting; loi asks before partitioning
loi launch                             # start it again later
```

`loi install` needs the phone in DFU mode and enough free space outside APFS (shrink iOS first, see Orchard's `docs/remove-ios.md`). It creates `loi_boot` (unless an Orchard XBOOTLDR exists; it is then shared and other systems' entries stay), `loi_vendor` (1 GiB), `loi_system` (6 GiB) and `loi_userdata` (the rest; Android formats it on first boot). Sizes are `--boot-mib`, `--vendor-mib`, `--system-mib`, `--min-userdata-gib`. The agent refuses a plan if the table changed since it was read, if a planned partition overlaps any existing one, or if a `loi_*` partition already exists. Every chunk is checked by SHA-256 when pushed and read back from the disk after writing. The record of what was installed goes to `out/<board>/install-record.json`.

## Important Note on IPSW Extraction vs. Drivers

Apple IPSW archives contain two distinct classes of files:
1. **Hardware firmware blobs** (Broadcom Wi-Fi/BT, Z2 touch, ANS2 NVMe, AOP, Calliope/SmartAmp audio, ISP camera, AVE video, Taptic waveforms, baseband/GNSS) — extracted locally via `blacktop/ipsw` and packaged directly into the private `/vendor/firmware` bundle for Linux `request_firmware()`.
2. **Darwin/XNU KEXTs** (e.g., Apple A11 G10 GPU, ISP, Haptics, Baseband drivers) — Mach-O IOKit binaries cannot execute directly inside a Linux kernel. `loi ipsw extract` unpacks DeviceTree & KEXT metadata to aid open-source Linux driver and Android AIDL HAL bridge development in `loi-kernel-apple` and `loi-vendor-a11`.

//! Pure-Rust non-blocking USB serial console reader, follower, and command runner
//! for the iPhone's `/dev/ttyACM*` (`05ac:4144`, `g_serial` / `console=ttyGS0,115200`).
//!
//! Uses `O_NOCTTY | O_NONBLOCK` + safe `rustix::termios` (`CLOCAL | CREAD`, raw
//! mode, `-HUPCL`) and `rustix::event::poll` so it never hangs on CDC-ACM carrier
//! detect lines, attaches within 50 ms of enumeration, flushes every chunk live to
//! disk, and handles mid-capture reboots cleanly.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::termios::{
    ControlModes, OptionalActions, QueueSelector, SpecialCodeIndex, tcflush, tcgetattr, tcsetattr,
};

const O_NOCTTY: i32 = 0x100;
const O_NONBLOCK: i32 = 0x800;

/// USB ID of the iPhone's serial console (g_serial, or an Orchard payload's ACM).
pub const IPHONE_USB_ID: (&str, &str) = ("05ac", "4144");

/// The `/dev/ttyACM*` whose USB device is the iPhone (`05ac:4144`), if attached.
/// Other phones (a Samsung's modem port, say) can hold lower ttyACM numbers.
pub fn find_iphone_tty() -> Option<std::path::PathBuf> {
    let mut found: Vec<_> = std::fs::read_dir("/sys/class/tty")
        .ok()?
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("ttyACM"))
        .filter(|e| {
            // device -> USB interface; its parent is the USB device with the IDs.
            let usb = e.path().join("device/..");
            let read = |f: &str| std::fs::read_to_string(usb.join(f)).unwrap_or_default();
            read("idVendor").trim() == IPHONE_USB_ID.0
                && read("idProduct").trim() == IPHONE_USB_ID.1
        })
        .map(|e| Path::new("/dev").join(e.file_name()))
        .collect();
    found.sort();
    found.into_iter().next()
}

/// Waits up to `wait` for the iPhone's console port to enumerate.
pub fn wait_for_iphone_tty(wait: Duration) -> Result<std::path::PathBuf> {
    let deadline = Instant::now() + wait;
    loop {
        if let Some(tty) = find_iphone_tty() {
            return Ok(tty);
        }
        anyhow::ensure!(
            Instant::now() < deadline,
            "no /dev/ttyACM* with USB ID {}:{} appeared within {}s",
            IPHONE_USB_ID.0,
            IPHONE_USB_ID.1,
            wait.as_secs()
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn open_serial(dev: &Path, write: bool) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(write)
        .custom_flags(O_NOCTTY | O_NONBLOCK)
        .open(dev)?;

    if let Ok(mut termios) = tcgetattr(&file) {
        termios.make_raw();
        termios.control_modes |= ControlModes::CLOCAL | ControlModes::CREAD;
        termios.control_modes.remove(ControlModes::HUPCL);
        termios.special_codes[SpecialCodeIndex::VMIN] = 0;
        termios.special_codes[SpecialCodeIndex::VTIME] = 0;
        let _ = tcsetattr(&file, OptionalActions::Now, &termios);
    }

    Ok(file)
}

fn wait_for_serial(dev: &Path, write: bool, wait: Duration) -> Option<File> {
    let deadline = Instant::now() + wait;
    loop {
        if let Ok(file) = open_serial(dev, write) {
            return Some(file);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Stream live logs from `dev` to stdout and optionally tee them to `log_path`.
///
/// If `duration` is `None`, follows until the device disconnects (or Ctrl+C).
/// If `idle_stop` is set, stops early once `total > 10 KiB` and no new bytes
/// arrive for `idle_stop`.
pub fn capture(
    dev: &Path,
    log_path: Option<&Path>,
    wait: Duration,
    duration: Option<Duration>,
    idle_stop: Option<Duration>,
    append: bool,
) -> Result<u64> {
    let Some(mut file) = wait_for_serial(dev, false, wait) else {
        println!(
            "[usb-console] Timed out waiting for {} after {}s.",
            dev.display(),
            wait.as_secs()
        );
        return Ok(0);
    };

    let mut log_file = match log_path {
        Some(p) => {
            if let Some(parent) = p.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let f = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(!append)
                .append(append)
                .open(p)
                .with_context(|| format!("failed to open log file {}", p.display()))?;
            Some(f)
        }
        None => None,
    };

    let dur_desc = match duration {
        Some(d) => format!("for {}s", d.as_secs()),
        None => "until disconnect (Ctrl+C to stop)".into(),
    };
    let log_desc = log_path
        .map(|p| format!(" -> {}", p.display()))
        .unwrap_or_default();
    println!(
        "[usb-console] Connected to {}! Streaming live logs {dur_desc}{log_desc}",
        dev.display()
    );

    let deadline = duration.map(|d| Instant::now() + d);
    let mut last_data = Instant::now();
    let mut total: u64 = 0;
    let mut pending = Vec::<u8>::new();
    let mut buf = [0u8; 8192];

    loop {
        if let Some(end) = deadline
            && Instant::now() >= end
        {
            break;
        }
        if let Some(idle) = idle_stop
            && total > 10_000
            && last_data.elapsed() >= idle
        {
            println!(
                "[usb-console] No new output for {}s; stopping capture early.",
                idle.as_secs()
            );
            break;
        }

        let timeout_ms: u64 = match deadline {
            Some(end) => end
                .saturating_duration_since(Instant::now())
                .as_millis()
                .clamp(10, 250) as u64,
            None => 250,
        };
        let ts = Timespec {
            tv_sec: (timeout_ms / 1000) as i64,
            tv_nsec: ((timeout_ms % 1000) * 1_000_000) as i64,
        };

        let mut fds = [PollFd::new(&file, PollFlags::IN)];
        match poll(&mut fds, Some(&ts)) {
            Ok(0) => continue,
            Ok(_) => {
                let revents = fds[0].revents();
                if revents.intersects(PollFlags::ERR | PollFlags::HUP | PollFlags::NVAL)
                    && !revents.contains(PollFlags::IN)
                {
                    println!("[usb-console] Device disconnected.");
                    break;
                }
            }
            Err(err) => {
                if err == rustix::io::Errno::INTR {
                    break;
                }
                println!("[usb-console] Poll error: {err}");
                break;
            }
        }

        match file.read(&mut buf) {
            Ok(0) => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Ok(n) => {
                let chunk = &buf[..n];
                total += n as u64;
                last_data = Instant::now();
                if let Some(ref mut lf) = log_file {
                    let _ = lf.write_all(chunk);
                    let _ = lf.flush();
                }
                pending.extend_from_slice(chunk);
                while let Some(pos) = pending.iter().position(|&b| b == b'\n') {
                    let line: Vec<u8> = pending.drain(..=pos).collect();
                    let trimmed = line
                        .strip_suffix(b"\n")
                        .unwrap_or(&line)
                        .strip_suffix(b"\r")
                        .unwrap_or(&line);
                    let text = String::from_utf8_lossy(trimmed);
                    if !text.is_empty() {
                        println!("{text}");
                    }
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => continue,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => break,
            Err(e) => {
                println!("[usb-console] Device disconnected ({e}).");
                break;
            }
        }
    }

    if !pending.is_empty() {
        let text = String::from_utf8_lossy(&pending);
        let text = text.trim_end_matches(['\r', '\n']);
        if !text.is_empty() {
            println!("{text}");
        }
    }

    let _ = tcflush(&file, QueueSelector::IOFlush);
    if let Some(p) = log_path {
        println!(
            "[usb-console] Capture complete: {total} bytes written to {}",
            p.display()
        );
    } else {
        println!("[usb-console] Capture complete: {total} bytes");
    }
    Ok(total)
}

/// Run a shell command on Android's live `console` service over the iPhone's serial port
/// and return the captured output between unique start/end markers.
pub fn exec_command(dev: &Path, command: &str, timeout: Duration) -> Result<String> {
    let mut file = open_serial(dev, true)
        .with_context(|| format!("failed to open {} for console exec", dev.display()))?;

    // Drain any buffered kernel output first.
    let mut drain = [0u8; 4096];
    let drain_end = Instant::now() + Duration::from_millis(150);
    while Instant::now() < drain_end {
        match file.read(&mut drain) {
            Ok(0) => break,
            Ok(_) => continue,
            Err(_) => break,
        }
    }

    let tag = format!("LOI_{}", std::process::id());
    let start_mark = format!("__BEGIN_{tag}__");
    let end_mark = format!("__END_{tag}__");
    // Split marker literals with "" in the command line so TTY echo never
    // false-matches the real start/end markers emitted by the shell.
    let payload =
        format!("\nprintf '\\n__BEG''IN_{tag}__\\n'; {command}; printf '\\n__EN''D_{tag}__\\n'\n");
    file.write_all(payload.as_bytes())
        .context("failed writing command to serial console")?;
    let _ = file.flush();

    let deadline = Instant::now() + timeout;
    let mut raw = Vec::<u8>::new();
    let mut buf = [0u8; 8192];
    while Instant::now() < deadline {
        let rem_ms = deadline
            .saturating_duration_since(Instant::now())
            .as_millis()
            .clamp(10, 200) as u64;
        let ts = Timespec {
            tv_sec: (rem_ms / 1000) as i64,
            tv_nsec: ((rem_ms % 1000) * 1_000_000) as i64,
        };
        let mut fds = [PollFd::new(&file, PollFlags::IN)];
        match poll(&mut fds, Some(&ts)) {
            Ok(0) => continue,
            Ok(_) => {}
            Err(rustix::io::Errno::INTR) => break,
            Err(_) => break,
        }
        match file.read(&mut buf) {
            Ok(0) => std::thread::sleep(Duration::from_millis(20)),
            Ok(n) => {
                raw.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&raw);
                if text.contains(&end_mark) {
                    break;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => continue,
            Err(_) => break,
        }
    }

    let _ = tcflush(&file, QueueSelector::IOFlush);
    let text = String::from_utf8_lossy(&raw).replace('\r', "");
    if let Some(after_start) = text.split(&start_mark).nth(1) {
        let body = after_start.split(&end_mark).next().unwrap_or(after_start);
        // Strip echoed command tail from the first line if present.
        let body = body.strip_prefix('\n').unwrap_or(body);
        return Ok(body.to_owned());
    }
    Ok(text)
}

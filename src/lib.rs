#![forbid(unsafe_code)]
// SPDX-License-Identifier: GPL-3.0-or-later
//! SigmaOS-systemd-fsck: systemd-fsck backend — filesystem check
//! orchestration like a real distro boot path.
//!
//! - fsck binary dispatch: `fsck.<fstype>` preferred, `fsck` fallback
//!   (the `fsck` wrapper does this itself; we model + verify).
//! - fstab passno analysis: pass=1 root, pass=2 others, pass=0 skip.
//! - ext-family state via `dumpe2fs -h` / `tune2fs -l` (`Filesystem
//!   state: clean` / `with errors`).
//! - Kernel cmdline `fsck.mode=`/`fsck.repair=` parsing (systemd's
//!   contract for rootfs checks).
//! - systemd-fsck units: `systemd-fsck-root.service`,
//!   `systemd-fsck@.service`, `systemd-fsckd` socket via systemctl.
//!
//! Env: `SIGMAOS_FSCK`, `SIGMAOS_DUMPE2FS`, `SIGMAOS_TUNE2FS`,
//! `SIGMAOS_SYSTEMCTL`.

use std::io;
use std::path::Path;
use std::process::Command;

fn env_bin(var: &str, default: &str) -> String {
    std::env::var(var).unwrap_or_else(|_| default.into())
}

// ================= fsck dispatch =================

/// fsck "modes" → argv flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FsckMode {
    /// -n: read-only check, no repair.
    CheckOnly,
    /// -a/-p: automatic repair (safe fixes only).
    AutoRepair,
    /// -y: assume yes to all repairs.
    ForceRepair,
    /// -f: force check even if clean.
    Force,
}

impl FsckMode {
    fn flags(self) -> &'static [&'static str] {
        match self {
            FsckMode::CheckOnly => &["-n"],
            FsckMode::AutoRepair => &["-a"],
            FsckMode::ForceRepair => &["-y"],
            FsckMode::Force => &["-f"],
        }
    }
}

/// Filesystems fsck natively handles (fsck.<type> exists or fsck
/// wrapper dispatches). Others (nfs, tmpfs, proc…) are skipped.
pub fn fsck_supported(fstype: &str) -> bool {
    matches!(
        fstype,
        "ext2"
            | "ext3"
            | "ext4"
            | "xfs"
            | "btrfs"
            | "vfat"
            | "msdos"
            | "exfat"
            | "f2fs"
            | "nilfs2"
            | "reiserfs"
            | "jfs"
            | "ocfs2"
    )
}

/// Resolve the fsck binary for an fstype: `fsck.<type>` if present
/// on PATH, else `fsck` (which itself dispatches).
pub fn fsck_binary(fstype: &str) -> Option<String> {
    if let Ok(custom) = std::env::var("SIGMAOS_FSCK") {
        if !custom.is_empty() {
            return Some(custom);
        }
    }
    let specific = format!("fsck.{fstype}");
    if which(&specific) {
        return Some(specific);
    }
    if which("fsck") {
        return Some("fsck".into());
    }
    None
}

fn which(name: &str) -> bool {
    let path = std::env::var("PATH").unwrap_or_default();
    path.split(':').any(|d| Path::new(d).join(name).is_file())
}

/// Build fsck argv for a device.
pub fn fsck_argv(device: &str, fstype: &str, mode: FsckMode) -> Option<Vec<String>> {
    if !fsck_supported(fstype) {
        return None;
    }
    let bin = fsck_binary(fstype)?;
    let wrapper = bin == "fsck";
    let mut argv = vec![bin];
    if wrapper && fstype != "auto" {
        // pass -t fstype so the wrapper picks fsck.<type>
        argv.push("-t".into());
        argv.push(fstype.into());
    }
    for f in mode.flags() {
        argv.push(f.to_string());
    }
    argv.push(device.into());
    Some(argv)
}

/// Run fsck on a device. Returns exit status; fsck exit codes:
/// 0=clean, 1=errors corrected, 2=corrected+reboot, 4=uncorrected,
/// 8=operational error, 16=usage, 32=canceled, 128=shared lib.
pub fn run_fsck(device: &str, fstype: &str, mode: FsckMode) -> io::Result<i32> {
    let argv = fsck_argv(device, fstype, mode)
        .ok_or_else(|| io::Error::other(format!("no fsck binary for {fstype}")))?;
    let st = Command::new(&argv[0]).args(&argv[1..]).status()?;
    Ok(st.code().unwrap_or(-1))
}

// ================= fstab passno analysis =================

/// A minimal fstab entry for fsck planning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FstabEntry {
    /// Device/spec.
    pub spec: String,
    /// Mount point.
    pub mount_point: String,
    /// Fstype.
    pub fstype: String,
    /// Options.
    pub options: Vec<String>,
    /// dump flag.
    pub dump: String,
    /// fsck passno.
    pub passno: u8,
}

/// Parse fstab (6-field, comments stripped).
pub fn parse_fstab(text: &str) -> Vec<FstabEntry> {
    let mut out = Vec::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 4 {
            continue;
        }
        out.push(FstabEntry {
            spec: unescape(parts[0]),
            mount_point: unescape(parts[1]),
            fstype: parts[2].to_string(),
            options: parts[3].split(',').map(str::to_string).collect(),
            dump: parts.get(4).copied().unwrap_or("0").to_string(),
            passno: parts.get(5).and_then(|s| s.parse().ok()).unwrap_or(0),
        });
    }
    out
}

fn unescape(s: &str) -> String {
    s.replace("\\040", " ")
        .replace("\\011", "\t")
        .replace("\\012", "\n")
        .replace("\\134", "\\")
}

/// Entries needing fsck at boot: passno > 0, fsck-supported type,
/// not pseudo-fs, has a real block device spec (skip UUID? no —
/// UUID= resolves via blkid; keep them, they're real).
pub fn entries_requiring_fsck(entries: &[FstabEntry]) -> Vec<&FstabEntry> {
    entries
        .iter()
        .filter(|e| {
            e.passno > 0
                && fsck_supported(&e.fstype)
                && !matches!(
                    e.fstype.as_str(),
                    "nfs" | "nfs4" | "cifs" | "smbfs" | "fuseblk"
                )
        })
        .collect()
}

/// Boot order: passno=1 first, then passno=2.
pub fn fsck_order(entries: &[FstabEntry]) -> Vec<&FstabEntry> {
    let mut v = entries_requiring_fsck(entries);
    v.sort_by_key(|e| e.passno);
    v
}

// ================= ext filesystem state =================

/// Filesystem state from dumpe2fs/tune2fs output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FsState {
    /// "Filesystem state: clean"
    Clean,
    /// "Filesystem state: clean with errors" or "not clean"
    HasErrors,
    /// "Filesystem state: checking" (fsck in progress)
    Checking,
    /// Couldn't determine.
    Unknown,
}

/// Parse `dumpe2fs -h` / `tune2fs -l` output for state + errors.
pub fn parse_ext_state(out: &str) -> (FsState, Option<u32>) {
    let mut state = FsState::Unknown;
    let mut errors: Option<u32> = None;
    for line in out.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("Filesystem state:") {
            let v = rest.trim().to_lowercase();
            state = if v.contains("not clean") {
                FsState::HasErrors
            } else if v.contains("check") {
                FsState::Checking
            } else if v.contains("clean") {
                FsState::Clean
            } else {
                FsState::Unknown
            };
        }
        if let Some(rest) = t.strip_prefix("Filesystem errors:") {
            errors = rest.trim().parse().ok();
        }
        // dumpe2fs prints "Filesystem features" etc; also handle
        // "State:" from tune2fs -l? tune2fs uses "Filesystem state:"
        // too. Some versions print "Filesystem error count:".
        if let Some(rest) = t.strip_prefix("Filesystem error count:") {
            errors = rest.trim().parse().ok();
        }
    }
    (state, errors)
}

/// Read ext fs state via dumpe2fs (preferred) or tune2fs -l.
pub fn ext_state(device: &str) -> io::Result<(FsState, Option<u32>)> {
    for (var, args) in [
        ("SIGMAOS_DUMPE2FS", vec!["-h"]),
        ("SIGMAOS_TUNE2FS", vec!["-l"]),
    ] {
        let bin = env_bin(
            var,
            if var.contains("DUMPE2FS") {
                "dumpe2fs"
            } else {
                "tune2fs"
            },
        );
        let mut cmd = Command::new(&bin);
        cmd.args(&args).arg(device);
        if let Ok(out) = cmd.output() {
            if out.status.success() {
                return Ok(parse_ext_state(&String::from_utf8_lossy(&out.stdout)));
            }
        }
    }
    Err(io::Error::other("no dumpe2fs/tune2fs available"))
}

// ================= kernel cmdline =================

/// fsck-related kernel cmdline params systemd understands:
/// fsck.mode=auto|skip|force, fsck.repair=preen|yes|no.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FsckCmdline {
    /// fsck.mode value.
    pub mode: Option<String>,
    /// fsck.repair value.
    pub repair: Option<String>,
}

/// Parse /proc/cmdline (or any cmdline text) for fsck.* params.
pub fn parse_cmdline(text: &str) -> FsckCmdline {
    let mut c = FsckCmdline::default();
    for tok in text.split_whitespace() {
        if let Some(v) = tok.strip_prefix("fsck.mode=") {
            c.mode = Some(v.to_string());
        } else if let Some(v) = tok.strip_prefix("fsck.repair=") {
            c.repair = Some(v.to_string());
        }
    }
    c
}

/// Read /proc/cmdline.
pub fn cmdline() -> io::Result<FsckCmdline> {
    Ok(parse_cmdline(&fs::read_to_string("/proc/cmdline")?))
}

// ================= systemd-fsck units =================

/// Relevant systemd units for fsck at boot.
pub const FSCK_UNITS: &[&str] = &[
    "systemd-fsck-root.service",
    "systemd-fsck@.service",
    "systemd-fsckd.service",
    "systemd-fsckd.socket",
];

/// systemctl is-enabled/is-active for fsck units.
pub fn unit_states() -> io::Result<Vec<(String, String, String)>> {
    let bin = env_bin("SIGMAOS_SYSTEMCTL", "systemctl");
    let mut out = Vec::new();
    for unit in FSCK_UNITS {
        let mut states = Vec::new();
        for verb in ["is-enabled", "is-active"] {
            if let Ok(o) = Command::new(&bin).args([verb, unit]).output() {
                states.push(String::from_utf8_lossy(&o.stdout).trim().to_string());
            } else {
                states.push("?".into());
            }
        }
        out.push((unit.to_string(), states[0].clone(), states[1].clone()));
    }
    Ok(out)
}

use std::fs;

pub mod sigmafsck;
pub mod sigmascheduledfsck;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fsck_argv_dispatch() {
        // ext4 → fsck.ext4 preferred
        let a = fsck_argv("/dev/sda1", "ext4", FsckMode::AutoRepair).unwrap();
        assert!(a[0].contains("fsck.ext4") || a[0] == "fsck");
        if a[0] == "fsck" {
            assert!(a.contains(&"-t".to_string()) || a.windows(2).any(|w| w == ["-t", "ext4"]));
        }
        // nfs unsupported
        assert!(fsck_argv("server:/x", "nfs", FsckMode::CheckOnly).is_none());
    }

    #[test]
    fn parse_fstab_entries() {
        let text = "# c\nUUID=abc / ext4 rw,relatime,errors=remount-ro 0 1\n/dev/sdb1 /data xfs defaults 0 2\ntmpfs /run tmpfs defaults 0 0\n";
        let e = parse_fstab(text);
        assert_eq!(e.len(), 3);
        assert_eq!(e[0].passno, 1);
        assert_eq!(e[1].passno, 2);
        assert_eq!(e[2].passno, 0);
        let need = fsck_order(&e);
        assert_eq!(need.len(), 2);
        assert_eq!(need[0].mount_point, "/");
        assert_eq!(need[1].mount_point, "/data");
    }

    #[test]
    fn ext_state_parse() {
        let clean = "Filesystem volume name:   <None>\nFilesystem state:         clean\nFilesystem errors:       0\n";
        let (s, n) = parse_ext_state(clean);
        assert_eq!(s, FsState::Clean);
        assert_eq!(n, Some(0));
        let dirty = "Filesystem state:         not clean\nFilesystem errors:       5\n";
        let (s2, n2) = parse_ext_state(dirty);
        assert_eq!(s2, FsState::HasErrors);
        assert_eq!(n2, Some(5));
    }

    #[test]
    fn cmdline_parse() {
        let c =
            parse_cmdline("BOOT_IMAGE=/vmlinuz root=UUID=x fsck.mode=force fsck.repair=yes quiet");
        assert_eq!(c.mode.as_deref(), Some("force"));
        assert_eq!(c.repair.as_deref(), Some("yes"));
        let c2 = parse_cmdline("root=/dev/sda1");
        assert!(c2.mode.is_none());
    }

    #[test]
    fn live_fsck_and_state() {
        // real /etc/fstab on this host
        if let Ok(text) = fs::read_to_string("/etc/fstab") {
            let e = parse_fstab(&text);
            eprintln!(
                "fstab: {} entries, {} need fsck",
                e.len(),
                entries_requiring_fsck(&e).len()
            );
        }
        if let Ok(c) = cmdline() {
            eprintln!("cmdline fsck: mode={:?} repair={:?}", c.mode, c.repair);
        }
        // ext4 root state via dumpe2fs if permitted
        if let Ok((s, n)) = ext_state("/dev/nvme0n1p2") {
            eprintln!("root fs state: {s:?} errors={n:?}");
        }
        if let Ok(units) = unit_states() {
            for (u, en, ac) in units {
                eprintln!("{u}: enabled={en} active={ac}");
            }
        }
    }
}

#![forbid(unsafe_code)]
//! SigmaOS-systemd-fsck — fsck orchestration CLI.
//!
//! Commands:
//!   plan [fstab]         show boot-time fsck order (passno)
//!   check <dev> <type> [mode]   run fsck (-n|-a|-y|-f)
//!   state <dev>          ext fs state via dumpe2fs/tune2fs
//!   cmdline              fsck.mode/fsck.repair from /proc/cmdline
//!   units                systemd-fsck* unit states
//!   supported <type>     is fstype fsck-supported?
//!
//! Env: SIGMAOS_FSCK, SIGMAOS_DUMPE2FS, SIGMAOS_TUNE2FS, SIGMAOS_SYSTEMCTL.

use std::process::ExitCode;

use systemd_fsck::{
    cmdline, ext_state, fsck_order, fsck_supported, parse_fstab, run_fsck, unit_states, FsState,
    FsckMode,
};

fn fail(msg: impl std::fmt::Display) -> ExitCode {
    eprintln!("sigmaos-fsck: {msg}");
    ExitCode::from(1)
}

fn usage() -> ExitCode {
    eprintln!("usage: sigmaos-fsck <plan|check|state|cmdline|units|supported> ...");
    ExitCode::from(2)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(cmd) = args.first() else {
        return usage();
    };
    match cmd.as_str() {
        "plan" => {
            let path = args.get(1).map(String::as_str).unwrap_or("/etc/fstab");
            let text = match std::fs::read_to_string(path) {
                Ok(t) => t,
                Err(e) => return fail(format!("{path}: {e}")),
            };
            let entries = parse_fstab(&text);
            let need = fsck_order(&entries);
            if need.is_empty() {
                println!("no filesystems require fsck at boot");
            }
            for e in need.iter() {
                println!(
                    "pass{}: {} {} ({}) -> {}",
                    e.passno,
                    e.spec,
                    e.mount_point,
                    e.fstype,
                    if fsck_supported(&e.fstype) {
                        "fsck"
                    } else {
                        "skip"
                    }
                );
            }
            ExitCode::SUCCESS
        }
        "check" => {
            let (Some(dev), Some(fstype)) = (args.get(1), args.get(2)) else {
                return usage();
            };
            let mode = match args.get(3).map(String::as_str).unwrap_or("auto") {
                "check" | "n" => FsckMode::CheckOnly,
                "auto" | "a" | "p" => FsckMode::AutoRepair,
                "force" | "y" => FsckMode::ForceRepair,
                "f" => FsckMode::Force,
                m => return fail(format!("bad mode '{m}'")),
            };
            match run_fsck(dev, fstype, mode) {
                Ok(code) => {
                    println!("fsck exit: {code}");
                    // fsck codes 0/1 are non-fatal; >=4 are errors
                    if code >= 4 {
                        ExitCode::from(1)
                    } else {
                        ExitCode::SUCCESS
                    }
                }
                Err(e) => fail(e),
            }
        }
        "state" => {
            let Some(dev) = args.get(1) else {
                return usage();
            };
            match ext_state(dev) {
                Ok((s, n)) => {
                    let sname = match s {
                        FsState::Clean => "clean",
                        FsState::HasErrors => "has-errors",
                        FsState::Checking => "checking",
                        FsState::Unknown => "unknown",
                    };
                    println!(
                        "state: {sname} errors: {}",
                        n.map(|e| e.to_string()).unwrap_or("?".into())
                    );
                    ExitCode::SUCCESS
                }
                Err(e) => fail(e),
            }
        }
        "cmdline" => match cmdline() {
            Ok(c) => {
                println!("fsck.mode={}", c.mode.as_deref().unwrap_or("(unset)"));
                println!("fsck.repair={}", c.repair.as_deref().unwrap_or("(unset)"));
                ExitCode::SUCCESS
            }
            Err(e) => fail(e),
        },
        "units" => match unit_states() {
            Ok(v) => {
                for (u, en, ac) in v {
                    println!("{u:<30} enabled={en:<10} active={ac}");
                }
                ExitCode::SUCCESS
            }
            Err(e) => fail(e),
        },
        "supported" => {
            let Some(t) = args.get(1) else { return usage() };
            if fsck_supported(t) {
                println!("{t}: supported");
                ExitCode::SUCCESS
            } else {
                println!("{t}: not fsck-supported");
                ExitCode::from(1)
            }
        }
        _ => usage(),
    }
}

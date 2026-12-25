//! Orchestration: parse the command line, pick the real or sandboxed system, run install /
//! uninstall (with windows, or silently). Windows only.

use crate::args::{self, Args, Mode};
use crate::gui;
use crate::install::{self, FirewallOutcome, InstallError, InstallOptions, UninstallOptions};
use crate::payload::{self, Entry};
use crate::plan::{self, Plan, Roots};
use crate::system::{FakeSystem, System};
use crate::{PAYLOAD, VERSION};
use std::path::{Path, PathBuf};
use std::time::Duration;

type SystemFactory = Box<dyn Fn() -> Box<dyn System + Send> + Send + Sync>;

const TITLE: &str = "WindowBridge Setup";

pub fn run() -> i32 {
    let args = match args::parse(std::env::args().skip(1)) {
        Ok(a) => a,
        Err(e) => {
            attach_parent_console();
            eprintln!("{e}\n\n{}", args::USAGE);
            return 2;
        }
    };
    match args.mode.clone() {
        Mode::Help => {
            attach_parent_console();
            println!("{}", args::USAGE);
            0
        }
        Mode::ListPayload => list_payload(),
        Mode::Install => install_main(&args),
        Mode::Uninstall => uninstall_main(&args),
        Mode::UninstallStage2(dir) => stage2_main(&args, &dir),
    }
}

fn attach_parent_console() {
    use windows::Win32::Foundation::GENERIC_WRITE;
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows::Win32::System::Console::{
        ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE,
        SetStdHandle,
    };
    use windows::core::w;
    // SAFETY: plain Win32 calls; failure (no parent console) just leaves output unattached.
    unsafe {
        if AttachConsole(ATTACH_PARENT_PROCESS).is_err() {
            return;
        }
        for std in [STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            let cur = GetStdHandle(std).unwrap_or_default();
            if (cur.is_invalid() || cur.0.is_null())
                && let Ok(h) = CreateFileW(
                    w!("CONOUT$"),
                    GENERIC_WRITE.0,
                    FILE_SHARE_WRITE,
                    None,
                    OPEN_EXISTING,
                    FILE_ATTRIBUTE_NORMAL,
                    None,
                )
            {
                let _ = SetStdHandle(std, h);
            }
        }
    }
}

/// Real roots + system, or the sandbox (everything redirected into one folder, fake system).
fn environment(args: &Args) -> Result<(Roots, SystemFactory), String> {
    if let Some(dir) = &args.sandbox {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        let roots = Roots {
            local_app_data: dir.join("Local"),
            app_data: dir.join("Roaming"),
            temp: dir.join("Temp"),
        };
        std::fs::create_dir_all(&roots.temp).map_err(|e| e.to_string())?;
        let d = dir.clone();
        Ok((
            roots,
            Box::new(move || Box::new(FakeSystem::persistent(&d)) as Box<dyn System + Send>),
        ))
    } else {
        Ok((
            Roots::from_env()?,
            Box::new(|| Box::new(crate::win::WinSystem) as Box<dyn System + Send>),
        ))
    }
}

fn list_payload() -> i32 {
    attach_parent_console();
    match payload::decode(PAYLOAD) {
        Ok(Some(entries)) => {
            for e in entries {
                println!("{}\t{}", e.name, e.data.len());
            }
            0
        }
        Ok(None) => {
            eprintln!("development build: no payload");
            3
        }
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

fn load_payload(silent: bool) -> Result<Vec<Entry>, i32> {
    match payload::decode(PAYLOAD) {
        Ok(Some(e)) => Ok(e),
        Ok(None) => {
            let m = "This is a development build with no payload, so there is nothing to install.";
            if silent {
                eprintln!("{m}");
            } else {
                gui::error(TITLE, m);
            }
            Err(3)
        }
        Err(e) => {
            if silent {
                eprintln!("{e}");
            } else {
                gui::error(TITLE, &e);
            }
            Err(1)
        }
    }
}

fn install_main(args: &Args) -> i32 {
    if args.silent {
        attach_parent_console();
    }
    let entries = match load_payload(args.silent) {
        Ok(e) => e,
        Err(c) => return c,
    };
    let (roots, make_system) = match environment(args) {
        Ok(v) => v,
        Err(e) => return fatal(args.silent, &e),
    };
    let self_exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => return fatal(args.silent, &e.to_string()),
    };
    let plan = plan::plan(&roots);

    if args.silent {
        let mut sys = make_system();
        let r = install::install(
            &entries,
            VERSION,
            &self_exe,
            &plan,
            &InstallOptions::default(),
            &mut *sys,
            &mut |m| println!("{m}"),
        );
        return match r {
            Ok(rep) => {
                for w in rep.warnings {
                    println!("note: {w}");
                }
                if let Some(v) = rep.previous_version {
                    println!("(replaced version {v})");
                }
                println!(
                    "WindowBridge {VERSION} installed in {} ({} files)",
                    plan.install_dir.display(),
                    rep.files
                );
                0
            }
            Err(InstallError::Newer(v)) => {
                eprintln!("A newer version ({v}) is already installed; nothing changed.");
                3
            }
            Err(e) => {
                eprintln!("{e}");
                1
            }
        };
    }

    let license = entries
        .iter()
        .find(|e| e.name == "LICENSE.txt")
        .map(|e| String::from_utf8_lossy(&e.data).into_owned())
        .unwrap_or_else(|| "The licence text is missing from this installer.".into());
    let existing_version = make_system().reg_get_string(plan::UNINSTALL_KEY, "DisplayVersion");
    gui::run_installer(gui::InstallerCtx {
        entries,
        version: VERSION.to_string(),
        license,
        plan,
        self_exe,
        existing_version,
        make_system,
    })
}

fn fatal(silent: bool, msg: &str) -> i32 {
    if silent {
        eprintln!("{msg}");
    } else {
        gui::error(TITLE, msg);
    }
    1
}

/// The install folder to remove: the folder this Uninstall.exe lives in, else the default one.
fn uninstall_plan(roots: &Roots, self_exe: &Path) -> Plan {
    let is_uninstaller = self_exe
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case(plan::UNINSTALLER));
    match self_exe.parent() {
        Some(dir) if is_uninstaller => plan::plan_for_dir(roots, dir.to_path_buf()),
        _ => plan::plan(roots),
    }
}

fn uninstall_main(args: &Args) -> i32 {
    if args.silent {
        attach_parent_console();
    }
    let (roots, make_system) = match environment(args) {
        Ok(v) => v,
        Err(e) => return fatal(args.silent, &e),
    };
    let self_exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => return fatal(args.silent, &e.to_string()),
    };
    let plan = uninstall_plan(&roots, &self_exe);
    let mut opts = UninstallOptions {
        self_exe,
        ..Default::default()
    };
    if let Some(s) = &args.sandbox {
        opts.stage2_extra = vec!["--sandbox".into(), s.display().to_string()];
    }

    if !plan::is_safe_install_dir(&plan.install_dir) {
        return fatal(
            args.silent,
            &format!(
                "WindowBridge does not seem to be installed in {}.",
                plan.install_dir.display()
            ),
        );
    }

    if args.silent {
        let mut sys = make_system();
        return match install::uninstall(&plan, &roots, &opts, &mut *sys, &mut |m| println!("{m}")) {
            Ok(rep) => {
                for w in rep.warnings {
                    println!("note: {w}");
                }
                println!("WindowBridge removed (settings kept).");
                0
            }
            Err(e) => {
                eprintln!("{e}");
                1
            }
        };
    }

    if !gui::ask(
        TITLE,
        "Remove WindowBridge from this computer?\n\nIf WindowBridge is running it will be stopped, and any windows it is showing will be put back.",
        false,
    ) {
        return 1;
    }
    let mut sys = make_system();
    if sys.firewall_rule_exists() {
        opts.remove_firewall = gui::ask(
            TITLE,
            "Also remove the network permission (Windows Firewall rule) that WindowBridge added?\n\nWindows will ask for permission.",
            false,
        );
    }
    opts.delete_settings = gui::ask(
        TITLE,
        &format!(
            "Also delete your WindowBridge settings and pairing?\n\n{}\n\nChoose No to keep them (recommended if you may reinstall).",
            plan.settings_dirs
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join("\n")
        ),
        true,
    );
    drop(sys);

    let (p2, r2, o2) = (plan.clone(), roots.clone(), opts.clone());
    let result = gui::run_with_progress(TITLE, "Removing WindowBridge...", move |progress| {
        let mut sys = make_system();
        install::uninstall(&p2, &r2, &o2, &mut *sys, progress)
    });
    match result {
        Ok(rep) => {
            let mut t = String::from("WindowBridge has been removed.");
            if rep.settings_deleted {
                t.push_str("\nYour settings were deleted.");
            } else {
                t.push_str("\nYour settings were kept.");
            }
            if matches!(rep.firewall_removed, Some(FirewallOutcome::Declined)) {
                t.push_str("\nThe network permission was left in place.");
            }
            for w in &rep.warnings {
                t.push_str(&format!("\nNote: {w}"));
            }
            gui::info(TITLE, &t);
            0
        }
        Err(e) => {
            gui::error(TITLE, &e);
            1
        }
    }
}

fn stage2_main(args: &Args, dir: &Path) -> i32 {
    let r = install::stage2_cleanup(dir, Duration::from_secs(60), &mut std::thread::sleep);
    // Remove this temporary copy, but only if it really is one of ours in the temp folder.
    if args.sandbox.is_none()
        && let Ok(me) = std::env::current_exe()
        && me
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("WindowBridge-uninstall-"))
        && me.parent().map(PathBuf::from) == Some(std::env::temp_dir())
    {
        crate::win::delete_self_later(&me);
    }
    i32::from(r.is_err())
}

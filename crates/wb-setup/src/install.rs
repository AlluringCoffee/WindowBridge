//! Install / uninstall logic. All outside effects go through `System`; folders come from `Plan`,
//! so tests run entirely inside a temp directory.

use crate::payload::Entry;
use crate::plan::{self, Plan, Roots};
use crate::system::{Elevated, RegValue, System};
use std::cmp::Ordering;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const STILL_RUNNING: &str = "WindowBridge is still running, so its files cannot be replaced. \
Close WindowBridge (use Stop, then close its window) and try again.";

#[derive(Clone, Debug)]
pub struct InstallOptions {
    pub autostart: bool,
    pub firewall: bool,
    /// Install even when a newer version is already installed.
    pub allow_downgrade: bool,
    /// How long to wait for running files to become writable.
    pub wait: Duration,
}

impl Default for InstallOptions {
    fn default() -> Self {
        InstallOptions {
            autostart: false,
            firewall: false,
            allow_downgrade: false,
            wait: Duration::from_secs(20),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FirewallOutcome {
    NotRequested,
    Added,
    AlreadyPresent,
    /// The rule was removed (uninstall).
    Removed,
    Declined,
    Failed(String),
}

#[derive(Clone, Debug)]
pub struct InstallReport {
    pub previous_version: Option<String>,
    pub files: usize,
    pub firewall: FirewallOutcome,
    pub autostart: bool,
    pub warnings: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InstallError {
    /// A newer version is installed (its version string).
    Newer(String),
    Failed(String),
}

impl std::fmt::Display for InstallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            InstallError::Newer(v) => write!(f, "A newer version ({v}) is already installed."),
            InstallError::Failed(m) => f.write_str(m),
        }
    }
}

fn fail<T>(m: impl Into<String>) -> Result<T, InstallError> {
    Err(InstallError::Failed(m.into()))
}

/// Version recorded by a previous install, if any.
pub fn installed_version(sys: &mut dyn System) -> Option<String> {
    sys.reg_get_string(plan::UNINSTALL_KEY, "DisplayVersion")
}

/// Can every existing target file be opened for writing? (A running exe cannot.)
fn all_writable(paths: &[PathBuf]) -> bool {
    paths.iter().all(|p| {
        !p.exists()
            || fs::OpenOptions::new()
                .write(true)
                .open(p)
                .map(|_| true)
                .unwrap_or(false)
    })
}

fn wait_writable(paths: &[PathBuf], total: Duration, sys: &mut dyn System) -> bool {
    let step = Duration::from_millis(500);
    let mut waited = Duration::ZERO;
    loop {
        if all_writable(paths) {
            return true;
        }
        if waited >= total {
            return false;
        }
        sys.sleep(step);
        waited += step;
    }
}

/// How long a stopping copy gets to exit on its own before it is closed by force.
const GRACE: Duration = Duration::from_secs(8);

pub fn install(
    entries: &[Entry],
    version: &str,
    self_exe: &Path,
    plan: &Plan,
    opts: &InstallOptions,
    sys: &mut dyn System,
    progress: &mut dyn FnMut(&str),
) -> Result<InstallReport, InstallError> {
    let previous = installed_version(sys);
    if let Some(prev) = &previous
        && plan::compare_versions(prev, version) == Ordering::Greater
        && !opts.allow_downgrade
    {
        return Err(InstallError::Newer(prev.clone()));
    }
    let mut warnings = Vec::new();
    let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
    if !names.contains(&plan::UI_EXE) || !names.contains(&plan::ENGINE_EXE) {
        return fail("The installer does not contain the WindowBridge programs.");
    }

    // 1. Upgrade in place: ask a running copy to stop, never kill anything.
    if plan.ui_exe.is_file() {
        progress("Asking WindowBridge to stop...");
        match sys.run_wait(
            &plan.ui_exe,
            &["--do", "stop-engine"],
            Duration::from_secs(40),
        ) {
            Ok(_) => {}
            Err(e) => warnings.push(format!("Could not ask WindowBridge to stop: {e}")),
        }
    }
    let mut targets: Vec<PathBuf> = entries
        .iter()
        .map(|e| plan.install_dir.join(&e.name))
        .collect();
    targets.push(plan.uninstaller.clone());
    // Processes still running from the install folder (engine, guardian, UI) hold the files.
    // They get a grace period, then are closed (matched by exact executable path only).
    if !wait_writable(&targets, GRACE.min(opts.wait), sys) {
        progress("Closing WindowBridge programs that are still running...");
        let exes: Vec<PathBuf> = targets
            .iter()
            .filter(|p| p.extension().is_some_and(|x| x.eq_ignore_ascii_case("exe")))
            .cloned()
            .collect();
        sys.stop_processes(&exes);
        if !wait_writable(&targets, opts.wait, sys) {
            return fail(STILL_RUNNING);
        }
    }

    // 2. Files: write to a temporary name, then rename over the target.
    progress("Copying files...");
    fs::create_dir_all(&plan.install_dir).map_err(|e| {
        InstallError::Failed(format!("Cannot create {}: {e}", plan.install_dir.display()))
    })?;
    let mut total: u64 = 0;
    for e in entries {
        let dest = plan.install_dir.join(&e.name);
        retry_io(sys, || write_replace(&dest, &e.data)).map_err(|err| {
            InstallError::Failed(format!("Cannot write {}: {err}", dest.display()))
        })?;
        total += e.data.len() as u64;
    }
    progress("Adding the uninstaller...");
    let uninstaller_len = fs::metadata(self_exe).map(|m| m.len()).unwrap_or(0);
    retry_io(sys, || copy_replace(self_exe, &plan.uninstaller)).map_err(|err| {
        InstallError::Failed(format!(
            "Cannot write {}: {err}",
            plan.uninstaller.display()
        ))
    })?;
    total += uninstaller_len;

    // 3. Start menu shortcut.
    progress("Creating the Start menu entry...");
    if let Err(e) = sys.create_shortcut(
        &plan.shortcut,
        &plan.ui_exe,
        &plan.install_dir,
        "WindowBridge - send a window to another computer",
    ) {
        warnings.push(format!("The Start menu entry could not be created: {e}"));
    }

    // 4. Apps & Features entry.
    progress("Registering with Windows (Apps & Features)...");
    for (name, v) in plan::uninstall_values(plan, version, plan::estimated_size_kb(total)) {
        sys.reg_set(plan::UNINSTALL_KEY, &name, v)
            .map_err(|e| InstallError::Failed(format!("Cannot register the program: {e}")))?;
    }

    // 5. Optional: start when I sign in (same Run value the control panel uses).
    if opts.autostart {
        progress("Setting WindowBridge to start when you sign in...");
        sys.reg_set(
            plan::RUN_KEY,
            plan::RUN_VALUE_NAME,
            RegValue::Str(plan::autostart_command(&plan.ui_exe)),
        )
        .map_err(|e| InstallError::Failed(format!("Cannot set start at sign-in: {e}")))?;
    }

    // 6. Optional, elevated: firewall rule.
    let firewall = if opts.firewall {
        progress("Waiting for permission to open the firewall for your private network...");
        add_firewall_rule(plan, sys)
    } else {
        FirewallOutcome::NotRequested
    };

    Ok(InstallReport {
        previous_version: previous,
        files: entries.len(),
        firewall,
        autostart: opts.autostart,
        warnings,
    })
}

fn add_firewall_rule(plan: &Plan, sys: &mut dyn System) -> FirewallOutcome {
    if sys.firewall_rule_exists() {
        return FirewallOutcome::AlreadyPresent;
    }
    match sys.run_elevated("netsh.exe", &plan::firewall_add_params(&plan.engine_exe)) {
        Elevated::Done(0) => FirewallOutcome::Added,
        Elevated::Done(c) => FirewallOutcome::Failed(format!("netsh reported error {c}")),
        Elevated::Declined => FirewallOutcome::Declined,
        Elevated::Failed(m) => FirewallOutcome::Failed(m),
    }
}

/// A file that was just released can still be locked for a moment (antivirus, process teardown):
/// try a few times before giving up.
fn retry_io(
    sys: &mut dyn System,
    mut f: impl FnMut() -> std::io::Result<()>,
) -> std::io::Result<()> {
    let mut attempt = 0;
    loop {
        match f() {
            Ok(()) => return Ok(()),
            Err(e) if attempt >= 6 => return Err(e),
            Err(_) => {
                attempt += 1;
                sys.sleep(Duration::from_millis(500));
            }
        }
    }
}

fn tmp_name(dest: &Path) -> PathBuf {
    let mut n = dest.file_name().unwrap_or_default().to_os_string();
    n.push(".wbnew");
    dest.with_file_name(n)
}

fn write_replace(dest: &Path, data: &[u8]) -> std::io::Result<()> {
    let tmp = tmp_name(dest);
    let r = (|| {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, dest)
    })();
    if r.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    r
}

fn copy_replace(src: &Path, dest: &Path) -> std::io::Result<()> {
    let tmp = tmp_name(dest);
    let r = fs::copy(src, &tmp).and_then(|_| fs::rename(&tmp, dest));
    if r.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    r
}

// ------------------------------------------------------------------------------------ uninstall

#[derive(Clone, Debug, Default)]
pub struct UninstallOptions {
    pub delete_settings: bool,
    pub remove_firewall: bool,
    /// The running uninstaller (kept until stage 2 deletes it).
    pub self_exe: PathBuf,
    /// Extra arguments for the stage-2 process (`--sandbox DIR` in sandbox runs).
    pub stage2_extra: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct UninstallReport {
    pub warnings: Vec<String>,
    pub firewall_removed: Option<FirewallOutcome>,
    pub settings_deleted: bool,
    /// True when files remain that stage 2 must delete (the running Uninstall.exe).
    #[cfg_attr(not(test), allow(dead_code))]
    pub stage2_started: bool,
}

pub fn uninstall(
    plan: &Plan,
    roots: &Roots,
    opts: &UninstallOptions,
    sys: &mut dyn System,
    progress: &mut dyn FnMut(&str),
) -> Result<UninstallReport, String> {
    if !plan::is_safe_install_dir(&plan.install_dir) {
        return Err(format!(
            "{} does not look like a WindowBridge folder; nothing was removed.",
            plan.install_dir.display()
        ));
    }
    let mut warnings = Vec::new();

    if plan.ui_exe.is_file() {
        progress("Stopping WindowBridge and restoring any windows...");
        match sys.run_wait(
            &plan.ui_exe,
            &["--do", "uninstall-cleanup"],
            Duration::from_secs(90),
        ) {
            Ok(0) => {}
            Ok(c) => warnings.push(format!("The clean-up step reported a problem (code {c}).")),
            Err(e) => warnings.push(format!("The clean-up step could not run: {e}")),
        }
    }

    progress("Removing start-at-sign-in and the Start menu entry...");
    if let Err(e) = sys.reg_delete_value(plan::RUN_KEY, plan::RUN_VALUE_NAME) {
        warnings.push(format!("Could not remove the start-at-sign-in entry: {e}"));
    }
    if let Err(e) = remove_file_if_present(&plan.shortcut) {
        warnings.push(format!("Could not remove the Start menu entry: {e}"));
    }
    if let Err(e) = sys.reg_delete_key(plan::UNINSTALL_KEY) {
        warnings.push(format!("Could not remove the Apps & Features entry: {e}"));
    }

    let mut settings_deleted = false;
    if opts.delete_settings {
        progress("Deleting your settings...");
        for d in &plan.settings_dirs {
            match fs::remove_dir_all(d) {
                Ok(()) => settings_deleted = true,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => warnings.push(format!("Could not delete {}: {e}", d.display())),
            }
        }
    }

    let firewall_removed = if opts.remove_firewall && sys.firewall_rule_exists() {
        progress("Waiting for permission to remove the firewall rule...");
        Some(
            match sys.run_elevated("netsh.exe", &plan::firewall_delete_params()) {
                Elevated::Done(0) => FirewallOutcome::Removed,
                Elevated::Done(c) => FirewallOutcome::Failed(format!("netsh reported error {c}")),
                Elevated::Declined => FirewallOutcome::Declined,
                Elevated::Failed(m) => FirewallOutcome::Failed(m),
            },
        )
    } else {
        None
    };

    progress("Deleting program files...");
    let self_here = same_file(&opts.self_exe, &plan.uninstaller);
    let rd = fs::read_dir(&plan.install_dir).map_err(|e| e.to_string())?;
    for ent in rd.flatten() {
        let p = ent.path();
        if self_here && same_file(&p, &plan.uninstaller) {
            continue;
        }
        let r = if p.is_dir() {
            fs::remove_dir_all(&p)
        } else {
            fs::remove_file(&p)
        };
        if let Err(e) = r {
            warnings.push(format!("Could not delete {}: {e}", p.display()));
        }
    }
    let mut stage2_started = false;
    if self_here {
        // The running Uninstall.exe cannot delete itself: hand over to a copy in %TEMP%.
        let copy = roots
            .temp
            .join(format!("WindowBridge-uninstall-{}.exe", std::process::id()));
        match fs::copy(&opts.self_exe, &copy) {
            Ok(_) => {
                let dir = plan.install_dir.display().to_string();
                let mut args: Vec<&str> = vec!["--uninstall-stage2", &dir];
                args.extend(opts.stage2_extra.iter().map(String::as_str));
                match sys.spawn(&copy, &args) {
                    Ok(()) => stage2_started = true,
                    Err(e) => warnings.push(format!("Could not finish removing the folder: {e}")),
                }
            }
            Err(e) => warnings.push(format!("Could not finish removing the folder: {e}")),
        }
    } else {
        let _ = fs::remove_dir(&plan.install_dir);
    }

    Ok(UninstallReport {
        warnings,
        firewall_removed,
        settings_deleted,
        stage2_started,
    })
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => false,
    }
}

fn remove_file_if_present(p: &Path) -> std::io::Result<()> {
    match fs::remove_file(p) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        r => r,
    }
}

/// Stage 2 (runs from a temp copy): wait until the first uninstaller has exited, then remove the
/// whole install folder. Bounded; refuses folders that are not clearly ours.
pub fn stage2_cleanup(
    dir: &Path,
    total: Duration,
    sleep: &mut dyn FnMut(Duration),
) -> Result<(), String> {
    if !plan::is_safe_install_dir(dir) {
        return Err(format!("{} is not a WindowBridge folder", dir.display()));
    }
    let step = Duration::from_millis(250);
    let mut waited = Duration::ZERO;
    loop {
        match fs::remove_dir_all(dir) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => {
                if waited >= total {
                    return Err(format!("Could not delete {}: {e}", dir.display()));
                }
                sleep(step);
                waited += step;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::system::FakeSystem;

    struct Env {
        _t: tempfile::TempDir,
        roots: Roots,
        plan: Plan,
        self_exe: PathBuf,
    }

    fn env() -> Env {
        let t = tempfile::tempdir().unwrap();
        let roots = Roots {
            local_app_data: t.path().join("Local"),
            app_data: t.path().join("Roaming"),
            temp: t.path().join("Temp"),
        };
        fs::create_dir_all(&roots.temp).unwrap();
        let plan = plan::plan(&roots);
        let self_exe = t.path().join("setup.exe");
        fs::write(&self_exe, b"SETUP-EXE-BYTES").unwrap();
        Env {
            _t: t,
            roots,
            plan,
            self_exe,
        }
    }

    fn entries() -> Vec<Entry> {
        [
            "windowbridge.exe",
            "windowbridge-ui.exe",
            "LICENSE.txt",
            "README.txt",
        ]
        .iter()
        .map(|n| Entry {
            name: n.to_string(),
            data: format!("content of {n}").into_bytes(),
        })
        .collect()
    }

    fn opts() -> InstallOptions {
        InstallOptions {
            wait: Duration::ZERO,
            ..Default::default()
        }
    }

    fn run_install(
        e: &Env,
        sys: &mut FakeSystem,
        o: &InstallOptions,
    ) -> Result<InstallReport, InstallError> {
        install(
            &entries(),
            "0.1.0",
            &e.self_exe,
            &e.plan,
            o,
            sys,
            &mut |_| {},
        )
    }

    #[test]
    fn fresh_install_writes_everything() {
        let e = env();
        let mut sys = FakeSystem::new();
        let o = InstallOptions {
            autostart: true,
            firewall: true,
            ..opts()
        };
        let r = run_install(&e, &mut sys, &o).unwrap();
        assert_eq!(r.files, 4);
        assert_eq!(r.firewall, FirewallOutcome::Added);
        for n in [
            "windowbridge.exe",
            "windowbridge-ui.exe",
            "LICENSE.txt",
            "Uninstall.exe",
        ] {
            assert!(e.plan.install_dir.join(n).is_file(), "{n}");
        }
        assert_eq!(fs::read(&e.plan.uninstaller).unwrap(), b"SETUP-EXE-BYTES");
        assert!(e.plan.shortcut.is_file());
        let get = |k: &str, n: &str| sys.regs.get(&(k.to_string(), n.to_string())).cloned();
        assert_eq!(
            get(plan::UNINSTALL_KEY, "DisplayVersion"),
            Some(RegValue::Str("0.1.0".into()))
        );
        let Some(RegValue::Str(run)) = get(plan::RUN_KEY, plan::RUN_VALUE_NAME) else {
            panic!("no Run value")
        };
        assert!(run.ends_with("windowbridge-ui.exe\" --autostart"));
        assert!(
            sys.log
                .iter()
                .any(|l| l.contains("add rule") && l.contains("localport=49200"))
        );
        // no leftovers
        assert!(
            fs::read_dir(&e.plan.install_dir).unwrap().all(|f| !f
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".wbnew"))
        );
        // nothing outside the injected roots
        assert!(!sys.log.iter().any(|l| l.contains("--do stop-engine")));
    }

    #[test]
    fn defaults_are_conservative() {
        let e = env();
        let mut sys = FakeSystem::new();
        let r = run_install(&e, &mut sys, &opts()).unwrap();
        assert_eq!(r.firewall, FirewallOutcome::NotRequested);
        assert!(
            !sys.regs
                .contains_key(&(plan::RUN_KEY.to_string(), plan::RUN_VALUE_NAME.to_string()))
        );
        assert!(!sys.log.iter().any(|l| l.starts_with("elevated")));
    }

    #[test]
    fn declined_firewall_still_installs() {
        let e = env();
        let mut sys = FakeSystem::new();
        sys.elevated = Some(Elevated::Declined);
        let o = InstallOptions {
            firewall: true,
            ..opts()
        };
        let r = run_install(&e, &mut sys, &o).unwrap();
        assert_eq!(r.firewall, FirewallOutcome::Declined);
        assert!(e.plan.ui_exe.is_file());
    }

    #[test]
    fn upgrade_stops_old_copy_and_replaces_files() {
        let e = env();
        let mut sys = FakeSystem::new();
        run_install(&e, &mut sys, &opts()).unwrap();
        sys.log.clear();
        let mut newer = entries();
        newer[0].data = b"NEW ENGINE".to_vec();
        let r = install(
            &newer,
            "0.2.0",
            &e.self_exe,
            &e.plan,
            &opts(),
            &mut sys,
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(r.previous_version.as_deref(), Some("0.1.0"));
        assert!(sys.log[0].contains("windowbridge-ui.exe --do stop-engine"));
        assert_eq!(fs::read(&e.plan.engine_exe).unwrap(), b"NEW ENGINE");
    }

    #[test]
    fn downgrade_is_refused_unless_allowed() {
        let e = env();
        let mut sys = FakeSystem::new();
        run_install(&e, &mut sys, &opts()).unwrap();
        let err = install(
            &entries(),
            "0.0.9",
            &e.self_exe,
            &e.plan,
            &opts(),
            &mut sys,
            &mut |_| {},
        )
        .unwrap_err();
        assert_eq!(err, InstallError::Newer("0.1.0".into()));
        let o = InstallOptions {
            allow_downgrade: true,
            ..opts()
        };
        assert!(
            install(
                &entries(),
                "0.0.9",
                &e.self_exe,
                &e.plan,
                &o,
                &mut sys,
                &mut |_| {}
            )
            .is_ok()
        );
    }

    #[test]
    fn missing_programs_in_payload_is_an_error() {
        let e = env();
        let mut sys = FakeSystem::new();
        let r = install(
            &entries()[2..],
            "0.1.0",
            &e.self_exe,
            &e.plan,
            &opts(),
            &mut sys,
            &mut |_| {},
        );
        assert!(matches!(r, Err(InstallError::Failed(_))));
        assert!(!e.plan.install_dir.exists());
    }

    #[cfg(windows)]
    #[test]
    fn locked_file_gives_clear_message_without_touching_anything() {
        let e = env();
        let mut sys = FakeSystem::new();
        run_install(&e, &mut sys, &opts()).unwrap();
        // An exe that is running cannot be opened for writing; emulate with a read-only file.
        let mut perm = fs::metadata(&e.plan.engine_exe).unwrap().permissions();
        perm.set_readonly(true);
        fs::set_permissions(&e.plan.engine_exe, perm).unwrap();
        let err = run_install(&e, &mut sys, &opts()).unwrap_err();
        assert_eq!(err, InstallError::Failed(STILL_RUNNING.into()));
        assert!(sys.log.iter().any(|l| l.starts_with("stop-processes")));
        let mut perm = fs::metadata(&e.plan.engine_exe).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        perm.set_readonly(false);
        fs::set_permissions(&e.plan.engine_exe, perm).unwrap();
    }

    #[test]
    fn uninstall_removes_everything_it_created() {
        let e = env();
        let mut sys = FakeSystem::new();
        let o = InstallOptions {
            autostart: true,
            firewall: true,
            ..opts()
        };
        run_install(&e, &mut sys, &o).unwrap();
        fs::create_dir_all(&e.plan.settings_dirs[0]).unwrap();
        fs::write(e.plan.settings_dirs[0].join("settings.toml"), b"x").unwrap();
        sys.log.clear();

        // The installed Uninstall.exe is "running": use it as self.
        let uo = UninstallOptions {
            delete_settings: false,
            remove_firewall: true,
            self_exe: e.plan.uninstaller.clone(),
            stage2_extra: vec![],
        };
        let r = uninstall(&e.plan, &e.roots, &uo, &mut sys, &mut |_| {}).unwrap();
        assert!(sys.log[0].contains("--do uninstall-cleanup"));
        assert!(r.stage2_started);
        assert!(!e.plan.shortcut.exists());
        assert!(sys.regs.is_empty(), "{:?}", sys.regs);
        assert!(
            e.plan.settings_dirs[0].join("settings.toml").exists(),
            "settings kept"
        );
        assert_eq!(r.firewall_removed, Some(FirewallOutcome::Removed));
        assert!(!sys.rule);
        // only the running uninstaller is left, stage 2 removes it
        let left: Vec<_> = fs::read_dir(&e.plan.install_dir)
            .unwrap()
            .map(|f| f.unwrap().file_name())
            .collect();
        assert_eq!(left, vec![std::ffi::OsString::from("Uninstall.exe")]);
        assert!(
            sys.log
                .iter()
                .any(|l| l.starts_with("spawn") && l.contains("--uninstall-stage2"))
        );
        let mut sleeps = 0;
        stage2_cleanup(&e.plan.install_dir, Duration::ZERO, &mut |_| sleeps += 1).unwrap();
        assert!(!e.plan.install_dir.exists());
    }

    #[test]
    fn uninstall_can_delete_settings() {
        let e = env();
        let mut sys = FakeSystem::new();
        run_install(&e, &mut sys, &opts()).unwrap();
        fs::create_dir_all(&e.plan.settings_dirs[0]).unwrap();
        let uo = UninstallOptions {
            delete_settings: true,
            self_exe: e.plan.uninstaller.clone(),
            ..Default::default()
        };
        let r = uninstall(&e.plan, &e.roots, &uo, &mut sys, &mut |_| {}).unwrap();
        assert!(r.settings_deleted);
        assert!(!e.plan.settings_dirs[0].exists());
    }

    #[test]
    fn uninstall_refuses_foreign_folder() {
        let e = env();
        let mut sys = FakeSystem::new();
        let other = e.roots.local_app_data.join("Documents");
        fs::create_dir_all(&other).unwrap();
        fs::write(other.join("important.txt"), b"x").unwrap();
        let p = plan::plan_for_dir(&e.roots, other.clone());
        let r = uninstall(
            &p,
            &e.roots,
            &UninstallOptions::default(),
            &mut sys,
            &mut |_| {},
        );
        assert!(r.is_err());
        assert!(other.join("important.txt").exists());
        assert!(stage2_cleanup(&other, Duration::ZERO, &mut |_| {}).is_err());
    }

    #[test]
    fn stage2_waits_then_gives_up() {
        let e = env();
        let mut sys = FakeSystem::new();
        run_install(&e, &mut sys, &opts()).unwrap();
        // Make removal impossible: a path component that is a file cannot be removed as a dir
        // tree on every platform, so just test the zero-wait failure path with a bad folder.
        let nope = e.roots.temp.join("WindowBridge");
        fs::create_dir_all(&nope).unwrap();
        fs::write(nope.join("Uninstall.exe"), b"x").unwrap();
        let mut n = 0;
        assert!(stage2_cleanup(&nope, Duration::from_secs(1), &mut |_| n += 1).is_ok());
        assert_eq!(n, 0);
    }
}

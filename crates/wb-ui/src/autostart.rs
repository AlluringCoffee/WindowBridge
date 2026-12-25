//! "Start WindowBridge when I log in": Windows HKCU Run value, Linux XDG autostart file. Both
//! run `windowbridge-ui --autostart`. The target is a trait so tests (and `WB_AUTOSTART_FILE`)
//! use a plain file in a temp directory and never touch the registry or the real autostart dir.

#![cfg_attr(windows, allow(dead_code))] // the systemd half is only used on Linux (tests run everywhere)

use std::path::{Path, PathBuf};

#[cfg_attr(not(windows), allow(dead_code))]
pub const RUN_VALUE_NAME: &str = "WindowBridge";

pub trait Autostart {
    fn is_enabled(&self) -> bool;
    fn enable(&self, exe: &Path) -> Result<(), String>;
    fn disable(&self) -> Result<(), String>;
}

/// `"C:\Program Files\WindowBridge\windowbridge-ui.exe" --autostart`
#[cfg_attr(not(windows), allow(dead_code))]
pub fn command_line(exe: &Path) -> String {
    format!("\"{}\" --autostart", exe.display())
}

/// XDG autostart entry (`~/.config/autostart/windowbridge.desktop`).
pub fn desktop_entry(exe: &Path) -> String {
    let e = exe
        .display()
        .to_string()
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    format!(
        "[Desktop Entry]\nType=Application\nName=WindowBridge\nComment=Start WindowBridge when you log in\n\
         Exec=\"{e}\" --autostart\nIcon=windowbridge\nTerminal=false\nX-GNOME-Autostart-enabled=true\n"
    )
}

/// A plain file holding the desktop entry (Linux, and every platform for tests).
pub struct FileAutostart(pub PathBuf);

impl Autostart for FileAutostart {
    fn is_enabled(&self) -> bool {
        self.0.is_file()
    }
    fn enable(&self, exe: &Path) -> Result<(), String> {
        if let Some(d) = self.0.parent() {
            std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
        }
        std::fs::write(&self.0, desktop_entry(exe)).map_err(|e| e.to_string())
    }
    fn disable(&self) -> Result<(), String> {
        match std::fs::remove_file(&self.0) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.to_string()),
        }
    }
}

// ---------------------------------------------------------------- Linux: systemd user service

pub const SERVICE_NAME: &str = "windowbridge.service";

/// Escape one word for a systemd `ExecStart=` line: wrapped in quotes, `\` and `"` escaped,
/// `%` (specifier) and `$` (variable) doubled.
fn systemd_quote(s: &str) -> String {
    let e = s
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('%', "%%")
        .replace('$', "$$");
    format!("\"{e}\"")
}

/// The user unit that keeps the engine running (and restarts it after a crash).
///
/// `WantedBy` includes both `default.target` (needed on X11 desktops such as XFCE/LightDM where
/// `graphical-session.target` stays inactive) and `graphical-session.target` (KDE/GNOME Wayland).
pub fn service_unit(exe: &Path) -> String {
    format!(
        "[Unit]\nDescription=WindowBridge (mouse, keyboard and window sharing)\n\
         After=graphical-session.target\nPartOf=graphical-session.target\nStartLimitIntervalSec=0\n\n\
         [Service]\nExecStart={} --do run-engine\nRestart=on-failure\nRestartSec=2\n\n\
         [Install]\nWantedBy=default.target graphical-session.target\n",
        systemd_quote(&exe.display().to_string())
    )
}

/// What one `systemctl --user` call did.
pub struct Ran {
    pub ok: bool,
    pub stdout: String,
}

/// Runs `systemctl --user <args>`; `None` = systemctl could not be run at all.
/// A trait so tests use a fake and never touch the real systemctl.
pub trait Systemctl {
    fn run(&self, args: &[&str]) -> Option<Ran>;
}

pub struct RealSystemctl;

impl Systemctl for RealSystemctl {
    fn run(&self, args: &[&str]) -> Option<Ran> {
        let out = std::process::Command::new("systemctl")
            .arg("--user")
            .args(args)
            .stdin(std::process::Stdio::null())
            .output()
            .ok()?;
        Some(Ran {
            ok: out.status.success(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        })
    }
}

fn succeeded(r: Option<Ran>) -> bool {
    r.is_some_and(|r| r.ok)
}

fn remove_if_present(p: &Path) -> Result<(), String> {
    match std::fs::remove_file(p) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}

/// `~/.config/systemd/user/windowbridge.service`
#[cfg_attr(windows, allow(dead_code))]
pub fn service_unit_path() -> Option<PathBuf> {
    Some(
        dirs::config_dir()?
            .join("systemd")
            .join("user")
            .join(SERVICE_NAME),
    )
}

/// `~/.config/autostart/windowbridge.desktop` (the older mechanism, also the fallback).
#[allow(dead_code)]
pub fn legacy_desktop_path() -> Option<PathBuf> {
    Some(
        dirs::config_dir()?
            .join("autostart")
            .join("windowbridge.desktop"),
    )
}

/// Linux autostart: a systemd user service, with the desktop file as the fallback when there is
/// no systemd user session. Compiled everywhere so the logic is testable.
pub struct SystemdAutostart {
    pub unit: PathBuf,
    pub legacy: PathBuf,
    pub sys: Box<dyn Systemctl + Send + Sync>,
}

impl Autostart for SystemdAutostart {
    fn is_enabled(&self) -> bool {
        if self.legacy.is_file() {
            return true;
        }
        self.unit.is_file()
            && self
                .sys
                .run(&["is-enabled", SERVICE_NAME])
                .is_some_and(|r| r.ok && r.stdout.trim() == "enabled")
    }

    fn enable(&self, exe: &Path) -> Result<(), String> {
        let fallback = || FileAutostart(self.legacy.clone()).enable(exe);
        let written = match self.unit.parent() {
            Some(d) => std::fs::create_dir_all(d).is_ok(),
            None => false,
        } && std::fs::write(&self.unit, service_unit(exe)).is_ok();
        // Not started here: the engine may already run from the control panel.
        if !written
            || !succeeded(self.sys.run(&["daemon-reload"]))
            || !succeeded(self.sys.run(&["enable", SERVICE_NAME]))
        {
            // No systemd user session: the desktop file does the job (and no unit is left
            // behind for start/stop to trust).
            let _ = remove_if_present(&self.unit);
            return fallback();
        }
        // Never both mechanisms at once.
        remove_if_present(&self.legacy)
    }

    fn disable(&self) -> Result<(), String> {
        // "not loaded" and a missing systemctl are fine: there is nothing to disable.
        let _ = self.sys.run(&["disable", SERVICE_NAME]);
        let unit = remove_if_present(&self.unit);
        let _ = self.sys.run(&["daemon-reload"]);
        let legacy = remove_if_present(&self.legacy);
        unit.and(legacy)
    }
}

/// True when the control panel should drive the engine through the systemd user service.
/// Never true in tests or with the `WB_AUTOSTART_FILE` / `WB_ENGINE_EXE` overrides.
#[cfg_attr(windows, allow(dead_code))]
pub fn service_installed() -> bool {
    if cfg!(test) || cfg!(windows) {
        return false;
    }
    if std::env::var_os("WB_AUTOSTART_FILE").is_some_and(|p| !p.is_empty()) {
        return false;
    }
    if std::env::var_os("WB_ENGINE_EXE").is_some_and(|p| !p.is_empty()) {
        return false;
    }
    service_unit_path().is_some_and(|p| p.is_file())
}

/// `systemctl --user <verb> windowbridge.service`; true when it succeeded.
#[cfg_attr(windows, allow(dead_code))]
pub fn service_ctl(verb: &str) -> bool {
    succeeded(RealSystemctl.run(&[verb, SERVICE_NAME]))
}

#[cfg(windows)]
pub struct RegistryAutostart;

#[cfg(windows)]
mod reg {
    use windows::Win32::Foundation::ERROR_FILE_NOT_FOUND;
    use windows::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_SZ, RegCloseKey,
        RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
    };
    use windows::core::{HSTRING, PCWSTR};

    const RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";

    fn open(access: windows::Win32::System::Registry::REG_SAM_FLAGS) -> Result<HKEY, String> {
        let mut k = HKEY::default();
        // SAFETY: out-pointer to a local HKEY; the key is closed by the callers.
        let r = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                &HSTRING::from(RUN_KEY),
                None,
                access,
                &mut k,
            )
        };
        if r.0 != 0 {
            return Err(format!("registry error {}", r.0));
        }
        Ok(k)
    }

    pub fn exists(name: &str) -> bool {
        let Ok(k) = open(KEY_QUERY_VALUE) else {
            return false;
        };
        // SAFETY: querying only the existence (no data buffer).
        let r = unsafe { RegQueryValueExW(k, &HSTRING::from(name), None, None, None, None) };
        // SAFETY: `k` was opened above.
        unsafe {
            let _ = RegCloseKey(k);
        }
        r.0 == 0
    }

    pub fn set(name: &str, value: &str) -> Result<(), String> {
        let k = open(KEY_SET_VALUE)?;
        let wide: Vec<u16> = value.encode_utf16().chain(std::iter::once(0)).collect();
        let bytes = wide.len() * 2;
        // SAFETY: `wide` is a NUL-terminated UTF-16 buffer of `bytes` bytes; `k` is open.
        let r = unsafe {
            RegSetValueExW(
                k,
                PCWSTR(HSTRING::from(name).as_ptr()),
                None,
                REG_SZ,
                Some(std::slice::from_raw_parts(
                    wide.as_ptr() as *const u8,
                    bytes,
                )),
            )
        };
        // SAFETY: `k` was opened above.
        unsafe {
            let _ = RegCloseKey(k);
        }
        if r.0 == 0 {
            Ok(())
        } else {
            Err(format!("registry error {}", r.0))
        }
    }

    pub fn remove(name: &str) -> Result<(), String> {
        let k = open(KEY_SET_VALUE)?;
        // SAFETY: `k` is open.
        let r = unsafe { RegDeleteValueW(k, &HSTRING::from(name)) };
        // SAFETY: `k` was opened above.
        unsafe {
            let _ = RegCloseKey(k);
        }
        if r.0 == 0 || r == ERROR_FILE_NOT_FOUND {
            Ok(())
        } else {
            Err(format!("registry error {}", r.0))
        }
    }
}

#[cfg(windows)]
impl Autostart for RegistryAutostart {
    fn is_enabled(&self) -> bool {
        reg::exists(RUN_VALUE_NAME)
    }
    fn enable(&self, exe: &Path) -> Result<(), String> {
        reg::set(RUN_VALUE_NAME, &command_line(exe))
    }
    fn disable(&self) -> Result<(), String> {
        reg::remove(RUN_VALUE_NAME)
    }
}

/// The real target for this OS; `WB_AUTOSTART_FILE` redirects to a plain file (headless tests).
pub fn default_target() -> Box<dyn Autostart + Send + Sync> {
    if let Some(p) = std::env::var_os("WB_AUTOSTART_FILE").filter(|p| !p.is_empty()) {
        return Box::new(FileAutostart(PathBuf::from(p)));
    }
    #[cfg(windows)]
    {
        Box::new(RegistryAutostart)
    }
    #[cfg(not(windows))]
    {
        let dir = dirs::config_dir().unwrap_or_else(|| PathBuf::from("."));
        Box::new(SystemdAutostart {
            unit: dir.join("systemd").join("user").join(SERVICE_NAME),
            legacy: dir.join("autostart").join("windowbridge.desktop"),
            sys: Box::new(RealSystemctl),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_line_and_desktop_entry() {
        let exe = Path::new("C:\\Program Files\\WindowBridge\\windowbridge-ui.exe");
        assert_eq!(
            command_line(exe),
            "\"C:\\Program Files\\WindowBridge\\windowbridge-ui.exe\" --autostart"
        );
        let d = desktop_entry(Path::new("/opt/windowbridge/windowbridge-ui"));
        assert!(d.contains("Exec=\"/opt/windowbridge/windowbridge-ui\" --autostart\n"));
        assert!(d.starts_with("[Desktop Entry]\n") && d.contains("Type=Application"));
    }

    #[test]
    fn file_target_enable_disable() {
        let d = tempfile::tempdir().unwrap();
        let t = FileAutostart(d.path().join("autostart").join("windowbridge.desktop"));
        assert!(!t.is_enabled());
        t.enable(Path::new("/x/windowbridge-ui")).unwrap();
        assert!(t.is_enabled());
        t.disable().unwrap();
        assert!(!t.is_enabled());
        t.disable().unwrap();
    }

    #[test]
    fn service_unit_text_and_escaping() {
        let u = service_unit(Path::new("/opt/window bridge/windowbridge-ui"));
        assert!(u.contains("ExecStart=\"/opt/window bridge/windowbridge-ui\" --do run-engine\n"));
        for l in [
            "After=graphical-session.target",
            "PartOf=graphical-session.target",
            "StartLimitIntervalSec=0",
            "Restart=on-failure",
            "RestartSec=2",
            "WantedBy=default.target graphical-session.target",
        ] {
            assert!(u.lines().any(|x| x == l), "{l}");
        }
        let u = service_unit(Path::new("/a\"b/100%/$x/c\\d"));
        assert!(u.contains("ExecStart=\"/a\\\"b/100%%/$$x/c\\\\d\" --do run-engine\n"));
    }

    /// Records every call; `ok_for` decides the answer (None = systemctl missing).
    struct Fake {
        calls: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        fail: &'static [&'static str],
        missing: bool,
        enabled_text: &'static str,
    }
    impl Systemctl for Fake {
        fn run(&self, args: &[&str]) -> Option<Ran> {
            self.calls.lock().unwrap().push(args.join(" "));
            if self.missing {
                return None;
            }
            let bad = self.fail.contains(&args[0]);
            Some(Ran {
                ok: !bad,
                stdout: if args[0] == "is-enabled" {
                    self.enabled_text.into()
                } else {
                    String::new()
                },
            })
        }
    }

    type Calls = std::sync::Arc<std::sync::Mutex<Vec<String>>>;

    fn systemd(
        dir: &Path,
        fail: &'static [&'static str],
        missing: bool,
        enabled_text: &'static str,
    ) -> (SystemdAutostart, Calls) {
        let calls: Calls = Default::default();
        let t = SystemdAutostart {
            unit: dir.join("systemd").join("user").join(SERVICE_NAME),
            legacy: dir.join("autostart").join("windowbridge.desktop"),
            sys: Box::new(Fake {
                calls: calls.clone(),
                fail,
                missing,
                enabled_text,
            }),
        };
        (t, calls)
    }

    #[test]
    fn systemd_enable_writes_unit_reloads_enables_and_drops_the_legacy_file() {
        let d = tempfile::tempdir().unwrap();
        let (t, calls) = systemd(d.path(), &[], false, "enabled\n");
        std::fs::create_dir_all(t.legacy.parent().unwrap()).unwrap();
        std::fs::write(&t.legacy, "x").unwrap();
        t.enable(Path::new("/x/windowbridge-ui")).unwrap();
        assert!(t.unit.is_file() && !t.legacy.exists());
        assert!(
            std::fs::read_to_string(&t.unit)
                .unwrap()
                .contains("ExecStart=\"/x/windowbridge-ui\" --do run-engine")
        );
        assert_eq!(
            *calls.lock().unwrap(),
            ["daemon-reload", "enable windowbridge.service"]
        );
        assert!(t.is_enabled());
    }

    #[test]
    fn systemd_enable_falls_back_to_the_desktop_file() {
        for (fail, missing) in [(&["enable"][..], false), (&[][..], true)] {
            let d = tempfile::tempdir().unwrap();
            let (t, _) = systemd(d.path(), fail, missing, "");
            t.enable(Path::new("/x/windowbridge-ui")).unwrap();
            assert!(!t.unit.exists(), "no unit left behind");
            assert!(t.legacy.is_file());
            assert!(t.is_enabled(), "the desktop file counts");
        }
    }

    #[test]
    fn systemd_is_enabled_needs_unit_and_enabled_answer() {
        let d = tempfile::tempdir().unwrap();
        let (t, calls) = systemd(d.path(), &[], false, "disabled\n");
        assert!(!t.is_enabled());
        assert!(
            calls.lock().unwrap().is_empty(),
            "no unit, no systemctl call"
        );
        std::fs::create_dir_all(t.unit.parent().unwrap()).unwrap();
        std::fs::write(&t.unit, "x").unwrap();
        assert!(!t.is_enabled());
        let (t2, _) = systemd(d.path(), &[], false, "enabled\n");
        assert!(t2.is_enabled());
    }

    #[test]
    fn systemd_disable_removes_everything_and_ignores_systemctl_errors() {
        let d = tempfile::tempdir().unwrap();
        let (t, calls) = systemd(d.path(), &["disable"], false, "");
        for p in [&t.unit, &t.legacy] {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, "x").unwrap();
        }
        t.disable().unwrap();
        assert!(!t.unit.exists() && !t.legacy.exists());
        assert_eq!(
            *calls.lock().unwrap(),
            ["disable windowbridge.service", "daemon-reload"]
        );
        t.disable().unwrap();
        let (t3, _) = systemd(d.path(), &[], true, "");
        t3.disable().unwrap();
    }
}

//! Pure planning: where things go, which registry values to write, command lines, versions.

use crate::system::RegValue;
use std::cmp::Ordering;
use std::path::{Path, PathBuf};

pub const APP_NAME: &str = "WindowBridge";
pub const PUBLISHER: &str = "Timothy Bunce";
/// Same HKCU Run value the control panel's autostart uses (crates/wb-ui/src/autostart.rs).
pub const RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
pub const RUN_VALUE_NAME: &str = "WindowBridge";
pub const UNINSTALL_KEY: &str =
    "Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\WindowBridge";
pub const FIREWALL_RULE: &str = "WindowBridge";
pub const UDP_PORT: u16 = 49200;
pub const UI_EXE: &str = "windowbridge-ui.exe";
pub const ENGINE_EXE: &str = "windowbridge.exe";
pub const UNINSTALLER: &str = "Uninstall.exe";

/// The three per-user roots everything is derived from (injected, so tests never touch the real ones).
#[derive(Clone, Debug)]
pub struct Roots {
    pub local_app_data: PathBuf,
    pub app_data: PathBuf,
    pub temp: PathBuf,
}

impl Roots {
    pub fn from_env() -> Result<Roots, String> {
        let get = |n: &str| {
            std::env::var_os(n)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .ok_or_else(|| format!("The environment variable {n} is not set."))
        };
        Ok(Roots {
            local_app_data: get("LOCALAPPDATA")?,
            app_data: get("APPDATA")?,
            temp: std::env::temp_dir(),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    pub install_dir: PathBuf,
    pub ui_exe: PathBuf,
    pub engine_exe: PathBuf,
    pub uninstaller: PathBuf,
    pub shortcut: PathBuf,
    /// Settings folders removed only when the user asks (same two folders Uninstall.cmd names).
    pub settings_dirs: Vec<PathBuf>,
}

pub fn plan(roots: &Roots) -> Plan {
    plan_for_dir(roots, roots.local_app_data.join("Programs").join(APP_NAME))
}

pub fn plan_for_dir(roots: &Roots, install_dir: PathBuf) -> Plan {
    Plan {
        ui_exe: install_dir.join(UI_EXE),
        engine_exe: install_dir.join(ENGINE_EXE),
        uninstaller: install_dir.join(UNINSTALLER),
        shortcut: roots
            .app_data
            .join("Microsoft")
            .join("Windows")
            .join("Start Menu")
            .join("Programs")
            .join("WindowBridge.lnk"),
        settings_dirs: vec![
            roots.app_data.join(APP_NAME),
            roots.local_app_data.join(APP_NAME),
        ],
        install_dir,
    }
}

/// Guard before deleting a folder recursively: it must be called "WindowBridge", hold our
/// uninstaller or control panel, and not be a drive root.
pub fn is_safe_install_dir(dir: &Path) -> bool {
    dir.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case(APP_NAME))
        && dir.parent().is_some_and(|p| p.parent().is_some())
        && (dir.join(UNINSTALLER).exists() || dir.join(UI_EXE).exists())
}

/// `"C:\...\windowbridge-ui.exe" --autostart` (identical to autostart::command_line in wb-ui).
pub fn autostart_command(ui_exe: &Path) -> String {
    format!("\"{}\" --autostart", ui_exe.display())
}

pub fn uninstall_values(plan: &Plan, version: &str, size_kb: u32) -> Vec<(String, RegValue)> {
    let s = RegValue::Str;
    let un = plan.uninstaller.display();
    vec![
        ("DisplayName".into(), s(APP_NAME.into())),
        ("DisplayVersion".into(), s(version.into())),
        ("Publisher".into(), s(PUBLISHER.into())),
        (
            "InstallLocation".into(),
            s(plan.install_dir.display().to_string()),
        ),
        ("UninstallString".into(), s(format!("\"{un}\" --uninstall"))),
        (
            "QuietUninstallString".into(),
            s(format!("\"{un}\" --uninstall --silent")),
        ),
        (
            "DisplayIcon".into(),
            s(format!("{},0", plan.ui_exe.display())),
        ),
        ("NoModify".into(), RegValue::Dword(1)),
        ("NoRepair".into(), RegValue::Dword(1)),
        ("EstimatedSize".into(), RegValue::Dword(size_kb)),
    ]
}

/// Parameters for `netsh` (run elevated through ShellExecuteEx "runas").
pub fn firewall_add_params(engine_exe: &Path) -> String {
    format!(
        "advfirewall firewall add rule name=\"{FIREWALL_RULE}\" dir=in action=allow protocol=UDP \
         localport={UDP_PORT} program=\"{}\" profile=private",
        engine_exe.display()
    )
}

pub fn firewall_delete_params() -> String {
    format!("advfirewall firewall delete rule name=\"{FIREWALL_RULE}\"")
}

fn version_parts(v: &str) -> Vec<u64> {
    v.split(['-', '+'])
        .next()
        .unwrap_or("")
        .split('.')
        .map(|p| p.trim().parse::<u64>().unwrap_or(0))
        .collect()
}

/// Numeric, dot-separated comparison; anything after `-`/`+` (e.g. "-beta") is ignored.
pub fn compare_versions(a: &str, b: &str) -> Ordering {
    let (mut x, mut y) = (version_parts(a), version_parts(b));
    let n = x.len().max(y.len());
    x.resize(n, 0);
    y.resize(n, 0);
    x.cmp(&y)
}

pub fn estimated_size_kb(total_bytes: u64) -> u32 {
    u32::try_from(total_bytes.div_ceil(1024)).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roots() -> Roots {
        Roots {
            local_app_data: PathBuf::from("C:\\U\\AppData\\Local"),
            app_data: PathBuf::from("C:\\U\\AppData\\Roaming"),
            temp: PathBuf::from("C:\\T"),
        }
    }

    #[test]
    fn plan_paths() {
        let p = plan(&roots());
        assert_eq!(
            p.install_dir,
            PathBuf::from("C:\\U\\AppData\\Local")
                .join("Programs")
                .join("WindowBridge")
        );
        assert!(p.ui_exe.ends_with("windowbridge-ui.exe"));
        assert!(p.uninstaller.ends_with("Uninstall.exe"));
        assert!(p.shortcut.ends_with("WindowBridge.lnk"));
        assert!(p.shortcut.to_string_lossy().contains("Start Menu"));
        assert_eq!(p.settings_dirs.len(), 2);
    }

    #[test]
    fn run_value_matches_ui() {
        let c = autostart_command(Path::new("C:\\x\\windowbridge-ui.exe"));
        assert_eq!(c, "\"C:\\x\\windowbridge-ui.exe\" --autostart");
        assert_eq!(RUN_VALUE_NAME, "WindowBridge");
    }

    #[test]
    fn registry_values() {
        let p = plan(&roots());
        let v = uninstall_values(&p, "0.1.0", 1234);
        let get = |n: &str| v.iter().find(|(k, _)| k == n).map(|(_, v)| v.clone());
        assert_eq!(
            get("Publisher"),
            Some(RegValue::Str("Timothy Bunce".into()))
        );
        assert_eq!(get("NoModify"), Some(RegValue::Dword(1)));
        assert_eq!(get("EstimatedSize"), Some(RegValue::Dword(1234)));
        let Some(RegValue::Str(u)) = get("UninstallString") else {
            panic!()
        };
        assert!(u.starts_with('"') && u.ends_with("Uninstall.exe\" --uninstall"));
        let Some(RegValue::Str(i)) = get("DisplayIcon") else {
            panic!()
        };
        assert!(i.ends_with("windowbridge-ui.exe,0"));
    }

    #[test]
    fn firewall_text() {
        let s = firewall_add_params(Path::new("C:\\p q\\windowbridge.exe"));
        assert!(
            s.contains("name=\"WindowBridge\" dir=in action=allow protocol=UDP localport=49200")
        );
        assert!(s.contains("program=\"C:\\p q\\windowbridge.exe\" profile=private"));
        assert_eq!(
            firewall_delete_params(),
            "advfirewall firewall delete rule name=\"WindowBridge\""
        );
    }

    #[test]
    fn versions() {
        use Ordering::*;
        assert_eq!(compare_versions("0.1.0", "0.1.0"), Equal);
        assert_eq!(compare_versions("0.1.0", "0.1"), Equal);
        assert_eq!(compare_versions("0.2.0", "0.1.9"), Greater);
        assert_eq!(compare_versions("0.9.0", "0.10.0"), Less);
        assert_eq!(compare_versions("1.0.0-beta", "1.0.0"), Equal);
    }

    #[test]
    fn safe_dir_guard() {
        let t = std::env::temp_dir().join(format!("wbsetup-guard-{}", std::process::id()));
        let good = t.join("WindowBridge");
        std::fs::create_dir_all(&good).unwrap();
        assert!(!is_safe_install_dir(&good)); // nothing of ours inside
        std::fs::write(good.join("Uninstall.exe"), b"x").unwrap();
        assert!(is_safe_install_dir(&good));
        let other = t.join("Other");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("Uninstall.exe"), b"x").unwrap();
        assert!(!is_safe_install_dir(&other));
        assert!(!is_safe_install_dir(Path::new("C:\\")));
        let _ = std::fs::remove_dir_all(&t);
    }

    #[test]
    fn size_kb() {
        assert_eq!(estimated_size_kb(0), 0);
        assert_eq!(estimated_size_kb(1025), 2);
    }
}

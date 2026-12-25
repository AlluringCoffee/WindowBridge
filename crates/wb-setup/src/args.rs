//! Command-line parsing (pure).

use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mode {
    Install,
    Uninstall,
    /// Second stage of the uninstaller, run from a copy in %TEMP% (argument: the install folder).
    UninstallStage2(PathBuf),
    /// Print the embedded file list (used by tools/package_release.py); no side effects.
    ListPayload,
    Help,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Args {
    pub mode: Mode,
    pub silent: bool,
    /// Test hook: redirect every side effect (folders, registry, shortcut, firewall, processes) into
    /// this folder and a recorded fake system. Nothing real is touched.
    pub sandbox: Option<PathBuf>,
}

pub const USAGE: &str = "WindowBridge setup\n\n\
  (no options)             install, with windows to click through\n\
  --silent                 install with the default choices, no windows, no firewall change\n\
  --uninstall              remove WindowBridge (run from the install folder)\n\
  --uninstall --silent     remove without questions (keeps your settings)\n\
  --list-payload           list the files this installer carries\n\
  --help                   this text";

pub fn parse<I: IntoIterator<Item = String>>(args: I) -> Result<Args, String> {
    let mut it = args.into_iter();
    let mut mode = Mode::Install;
    let mut silent = false;
    let mut sandbox = None;
    let mut uninstall = false;
    while let Some(a) = it.next() {
        match a.as_str() {
            "--silent" | "/S" | "/s" => silent = true,
            "--uninstall" => uninstall = true,
            "--uninstall-stage2" => {
                let d = it
                    .next()
                    .ok_or_else(|| "--uninstall-stage2 needs a folder".to_string())?;
                mode = Mode::UninstallStage2(PathBuf::from(d));
            }
            "--sandbox" => {
                let d = it
                    .next()
                    .ok_or_else(|| "--sandbox needs a folder".to_string())?;
                sandbox = Some(PathBuf::from(d));
            }
            "--list-payload" => mode = Mode::ListPayload,
            "--help" | "-h" | "/?" => mode = Mode::Help,
            other => return Err(format!("unknown option {other:?}")),
        }
    }
    if uninstall && mode == Mode::Install {
        mode = Mode::Uninstall;
    }
    Ok(Args {
        mode,
        silent,
        sandbox,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(v: &[&str]) -> Result<Args, String> {
        parse(v.iter().map(|s| s.to_string()))
    }

    #[test]
    fn modes() {
        assert_eq!(p(&[]).unwrap().mode, Mode::Install);
        assert!(p(&["--silent"]).unwrap().silent);
        let u = p(&["--uninstall", "--silent"]).unwrap();
        assert_eq!((u.mode, u.silent), (Mode::Uninstall, true));
        assert_eq!(
            p(&["--uninstall-stage2", "C:\\x"]).unwrap().mode,
            Mode::UninstallStage2("C:\\x".into())
        );
        assert_eq!(p(&["--list-payload"]).unwrap().mode, Mode::ListPayload);
        assert_eq!(
            p(&["--sandbox", "D"]).unwrap().sandbox,
            Some(PathBuf::from("D"))
        );
    }

    #[test]
    fn errors() {
        assert!(p(&["--bogus"]).is_err());
        assert!(p(&["--uninstall-stage2"]).is_err());
        assert!(p(&["--sandbox"]).is_err());
    }
}

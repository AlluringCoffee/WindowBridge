//! Every side effect outside plain files goes through the `System` trait: registry, shortcut,
//! processes and the elevated firewall step. The real implementation lives in `win.rs`;
//! `FakeSystem` records the calls (tests, and `--sandbox` runs) and touches nothing real.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RegValue {
    Str(String),
    Dword(u32),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Elevated {
    /// The elevated program ran; its exit code.
    Done(i32),
    /// The user said no at the Windows permission prompt.
    Declined,
    Failed(String),
}

pub trait System {
    fn reg_set(&mut self, key: &str, name: &str, value: RegValue) -> Result<(), String>;
    fn reg_get_string(&mut self, key: &str, name: &str) -> Option<String>;
    fn reg_delete_value(&mut self, key: &str, name: &str) -> Result<(), String>;
    fn reg_delete_key(&mut self, key: &str) -> Result<(), String>;
    fn create_shortcut(
        &mut self,
        link: &Path,
        target: &Path,
        workdir: &Path,
        description: &str,
    ) -> Result<(), String>;
    /// Run a program hidden and wait for it (bounded). Returns its exit code.
    fn run_wait(&mut self, exe: &Path, args: &[&str], timeout: Duration) -> Result<i32, String>;
    /// Run `exe params` with administrator rights (UAC prompt) and wait for it.
    fn run_elevated(&mut self, exe: &str, params: &str) -> Elevated;
    /// Is the WindowBridge inbound rule already present? (Needs no elevation.)
    fn firewall_rule_exists(&mut self) -> bool;
    /// Start a program and do not wait.
    fn spawn(&mut self, exe: &Path, args: &[&str]) -> Result<(), String>;
    fn sleep(&mut self, d: Duration);
    /// Terminate running processes whose executable is exactly one of `exes` (full path match,
    /// never by name alone; never this process). Returns how many were found.
    fn stop_processes(&mut self, exes: &[PathBuf]) -> usize;
}

/// In-memory stand-in. With `persist` set, registry and rule state are kept in a text file so
/// separate `--sandbox` runs (install, then uninstall) see each other; calls go to `log_file`.
#[derive(Default)]
pub struct FakeSystem {
    pub regs: BTreeMap<(String, String), RegValue>,
    pub rule: bool,
    pub log: Vec<String>,
    /// What `run_elevated` answers.
    pub elevated: Option<Elevated>,
    /// Exit code `run_wait` answers.
    pub run_code: i32,
    persist: Option<PathBuf>,
    log_file: Option<PathBuf>,
}

impl FakeSystem {
    pub fn new() -> FakeSystem {
        FakeSystem {
            elevated: Some(Elevated::Done(0)),
            ..Default::default()
        }
    }

    /// State and log live in `dir/fake-system.txt` and `dir/fake-system.log`.
    pub fn persistent(dir: &Path) -> FakeSystem {
        let mut s = FakeSystem::new();
        let state = dir.join("fake-system.txt");
        if let Ok(text) = std::fs::read_to_string(&state) {
            for line in text.lines() {
                let f: Vec<&str> = line.splitn(5, '\t').collect();
                match f.as_slice() {
                    ["R", k, n, "S", v] => {
                        s.regs
                            .insert((k.to_string(), n.to_string()), RegValue::Str(v.to_string()));
                    }
                    ["R", k, n, "D", v] => {
                        s.regs.insert(
                            (k.to_string(), n.to_string()),
                            RegValue::Dword(v.parse().unwrap_or(0)),
                        );
                    }
                    ["F", "1"] => s.rule = true,
                    _ => {}
                }
            }
        }
        s.persist = Some(state);
        s.log_file = Some(dir.join("fake-system.log"));
        s
    }

    fn note(&mut self, line: String) {
        if let Some(p) = &self.log_file
            && let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(p)
        {
            use std::io::Write;
            let _ = writeln!(f, "{line}");
        }
        self.log.push(line);
    }

    fn save(&self) {
        let Some(p) = &self.persist else { return };
        let mut t = String::new();
        for ((k, n), v) in &self.regs {
            match v {
                RegValue::Str(s) => t.push_str(&format!("R\t{k}\t{n}\tS\t{s}\n")),
                RegValue::Dword(d) => t.push_str(&format!("R\t{k}\t{n}\tD\t{d}\n")),
            }
        }
        if self.rule {
            t.push_str("F\t1\n");
        }
        let _ = std::fs::write(p, t);
    }
}

impl System for FakeSystem {
    fn reg_set(&mut self, key: &str, name: &str, value: RegValue) -> Result<(), String> {
        self.note(format!("reg set {key} {name} = {value:?}"));
        self.regs.insert((key.into(), name.into()), value);
        self.save();
        Ok(())
    }
    fn reg_get_string(&mut self, key: &str, name: &str) -> Option<String> {
        match self.regs.get(&(key.to_string(), name.to_string())) {
            Some(RegValue::Str(s)) => Some(s.clone()),
            _ => None,
        }
    }
    fn reg_delete_value(&mut self, key: &str, name: &str) -> Result<(), String> {
        self.note(format!("reg delete value {key} {name}"));
        self.regs.remove(&(key.to_string(), name.to_string()));
        self.save();
        Ok(())
    }
    fn reg_delete_key(&mut self, key: &str) -> Result<(), String> {
        self.note(format!("reg delete key {key}"));
        self.regs.retain(|(k, _), _| k != key);
        self.save();
        Ok(())
    }
    fn create_shortcut(
        &mut self,
        link: &Path,
        target: &Path,
        workdir: &Path,
        description: &str,
    ) -> Result<(), String> {
        self.note(format!(
            "shortcut {} -> {} (dir {}, {description})",
            link.display(),
            target.display(),
            workdir.display()
        ));
        if let Some(d) = link.parent() {
            std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
        }
        std::fs::write(link, format!("fake shortcut to {}\n", target.display()))
            .map_err(|e| e.to_string())
    }
    fn run_wait(&mut self, exe: &Path, args: &[&str], _t: Duration) -> Result<i32, String> {
        self.note(format!("run {} {}", exe.display(), args.join(" ")));
        Ok(self.run_code)
    }
    fn run_elevated(&mut self, exe: &str, params: &str) -> Elevated {
        self.note(format!("elevated {exe} {params}"));
        let r = self.elevated.clone().unwrap_or(Elevated::Done(0));
        if r == Elevated::Done(0) {
            self.rule = params.contains(" add rule ");
            self.save();
        }
        r
    }
    fn firewall_rule_exists(&mut self) -> bool {
        self.rule
    }
    fn spawn(&mut self, exe: &Path, args: &[&str]) -> Result<(), String> {
        self.note(format!("spawn {} {}", exe.display(), args.join(" ")));
        Ok(())
    }
    fn sleep(&mut self, _d: Duration) {}
    fn stop_processes(&mut self, exes: &[PathBuf]) -> usize {
        self.note(format!("stop-processes {}", exes.len()));
        0
    }
}

//! The real `System`: HKCU registry, Start menu shortcut (IShellLink), hidden child processes and
//! the one elevated step (ShellExecuteExW "runas"). Windows only.

use crate::system::{Elevated, RegValue, System};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_CANCELLED, ERROR_FILE_NOT_FOUND, GetLastError,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CoUninitialize, IPersistFile,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, KEY_WRITE, REG_DWORD,
    REG_OPTION_NON_VOLATILE, REG_SZ, REG_VALUE_TYPE, RegCloseKey, RegCreateKeyExW, RegDeleteTreeW,
    RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
};
use windows::Win32::System::Threading::{
    GetCurrentProcessId, GetExitCodeProcess, INFINITE, OpenProcess, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
    QueryFullProcessImageNameW, TerminateProcess, WaitForSingleObject,
};
use windows::Win32::UI::Shell::{
    IShellLinkW, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW, ShellLink,
};
use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;
use windows::core::{HSTRING, Interface, PCWSTR};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub struct WinSystem;

fn reg_err(code: u32) -> String {
    format!("registry error {code}")
}

fn system32(name: &str) -> PathBuf {
    let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
    PathBuf::from(root).join("System32").join(name)
}

impl System for WinSystem {
    fn reg_set(&mut self, key: &str, name: &str, value: RegValue) -> Result<(), String> {
        let mut k = HKEY::default();
        // SAFETY: out-pointer to a local HKEY, closed below.
        let r = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                &HSTRING::from(key),
                None,
                PCWSTR::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_WRITE,
                None,
                &mut k,
                None,
            )
        };
        if r.0 != 0 {
            return Err(reg_err(r.0));
        }
        let (ty, bytes): (REG_VALUE_TYPE, Vec<u8>) = match &value {
            RegValue::Str(s) => (
                REG_SZ,
                s.encode_utf16()
                    .chain(std::iter::once(0))
                    .flat_map(u16::to_le_bytes)
                    .collect(),
            ),
            RegValue::Dword(d) => (REG_DWORD, d.to_le_bytes().to_vec()),
        };
        // SAFETY: `k` is open; `bytes` is a correctly sized value of type `ty`.
        let r = unsafe { RegSetValueExW(k, &HSTRING::from(name), None, ty, Some(&bytes)) };
        // SAFETY: `k` was opened above.
        unsafe {
            let _ = RegCloseKey(k);
        }
        if r.0 == 0 { Ok(()) } else { Err(reg_err(r.0)) }
    }

    fn reg_get_string(&mut self, key: &str, name: &str) -> Option<String> {
        let mut k = HKEY::default();
        // SAFETY: out-pointer to a local HKEY, closed below.
        let r = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                &HSTRING::from(key),
                None,
                KEY_QUERY_VALUE,
                &mut k,
            )
        };
        if r.0 != 0 {
            return None;
        }
        let mut ty = REG_VALUE_TYPE(0);
        let mut size: u32 = 0;
        let n = HSTRING::from(name);
        // SAFETY: size query only.
        let q = unsafe { RegQueryValueExW(k, &n, None, Some(&mut ty), None, Some(&mut size)) };
        let mut out = None;
        if q.0 == 0 && ty == REG_SZ && size >= 2 {
            let mut buf = vec![0u8; size as usize];
            // SAFETY: `buf` has `size` bytes.
            let q2 = unsafe {
                RegQueryValueExW(
                    k,
                    &n,
                    None,
                    Some(&mut ty),
                    Some(buf.as_mut_ptr()),
                    Some(&mut size),
                )
            };
            if q2.0 == 0 {
                let w: Vec<u16> = buf[..size as usize]
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|c| u16::from_le_bytes(*c))
                    .take_while(|&c| c != 0)
                    .collect();
                out = Some(String::from_utf16_lossy(&w));
            }
        }
        // SAFETY: `k` was opened above.
        unsafe {
            let _ = RegCloseKey(k);
        }
        out
    }

    fn reg_delete_value(&mut self, key: &str, name: &str) -> Result<(), String> {
        let mut k = HKEY::default();
        // SAFETY: out-pointer to a local HKEY, closed below.
        let r = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                &HSTRING::from(key),
                None,
                KEY_SET_VALUE,
                &mut k,
            )
        };
        if r == ERROR_FILE_NOT_FOUND {
            return Ok(());
        }
        if r.0 != 0 {
            return Err(reg_err(r.0));
        }
        // SAFETY: `k` is open.
        let d = unsafe { RegDeleteValueW(k, &HSTRING::from(name)) };
        // SAFETY: `k` was opened above.
        unsafe {
            let _ = RegCloseKey(k);
        }
        if d.0 == 0 || d == ERROR_FILE_NOT_FOUND {
            Ok(())
        } else {
            Err(reg_err(d.0))
        }
    }

    fn reg_delete_key(&mut self, key: &str) -> Result<(), String> {
        // SAFETY: plain call; `key` is a subkey of HKCU.
        let r = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, &HSTRING::from(key)) };
        if r.0 == 0 || r == ERROR_FILE_NOT_FOUND {
            Ok(())
        } else {
            Err(reg_err(r.0))
        }
    }

    fn create_shortcut(
        &mut self,
        link: &Path,
        target: &Path,
        workdir: &Path,
        description: &str,
    ) -> Result<(), String> {
        if let Some(d) = link.parent() {
            std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
        }
        // SAFETY: COM is initialised and released on this thread around the calls; all interface
        // pointers are owned by the windows-crate wrappers.
        unsafe {
            let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let inited = hr.is_ok();
            let r = (|| -> windows::core::Result<()> {
                let sl: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
                sl.SetPath(&HSTRING::from(target.as_os_str()))?;
                sl.SetWorkingDirectory(&HSTRING::from(workdir.as_os_str()))?;
                sl.SetDescription(&HSTRING::from(description))?;
                sl.SetIconLocation(&HSTRING::from(target.as_os_str()), 0)?;
                let pf: IPersistFile = sl.cast()?;
                pf.Save(&HSTRING::from(link.as_os_str()), true)?;
                Ok(())
            })();
            if inited {
                CoUninitialize();
            }
            r.map_err(|e| e.to_string())
        }
    }

    fn run_wait(&mut self, exe: &Path, args: &[&str], timeout: Duration) -> Result<i32, String> {
        let mut child = std::process::Command::new(exe)
            .args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| e.to_string())?;
        let start = Instant::now();
        loop {
            match child.try_wait() {
                Ok(Some(st)) => return Ok(st.code().unwrap_or(-1)),
                Ok(None) => {
                    if start.elapsed() >= timeout {
                        // Never kill it: just stop waiting.
                        return Err("it did not finish in time".into());
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                Err(e) => return Err(e.to_string()),
            }
        }
    }

    fn run_elevated(&mut self, exe: &str, params: &str) -> Elevated {
        let file = if exe.eq_ignore_ascii_case("netsh.exe") {
            system32("netsh.exe")
        } else {
            PathBuf::from(exe)
        };
        let verb = HSTRING::from("runas");
        let file = HSTRING::from(file.as_os_str());
        let params = HSTRING::from(params);
        let mut info = SHELLEXECUTEINFOW {
            cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOCLOSEPROCESS,
            lpVerb: PCWSTR(verb.as_ptr()),
            lpFile: PCWSTR(file.as_ptr()),
            lpParameters: PCWSTR(params.as_ptr()),
            nShow: SW_HIDE.0,
            ..Default::default()
        };
        // SAFETY: `info` is fully initialised and the string buffers outlive the call.
        unsafe {
            if let Err(e) = ShellExecuteExW(&mut info) {
                return if GetLastError() == ERROR_CANCELLED {
                    Elevated::Declined
                } else {
                    Elevated::Failed(e.to_string())
                };
            }
            if info.hProcess.is_invalid() {
                return Elevated::Failed("no process handle".into());
            }
            let _ = WaitForSingleObject(info.hProcess, 60_000.min(INFINITE - 1));
            let mut code = 0u32;
            let ok = GetExitCodeProcess(info.hProcess, &mut code).is_ok();
            let _ = CloseHandle(info.hProcess);
            if !ok {
                return Elevated::Failed("could not read the exit code".into());
            }
            if code == 259 {
                return Elevated::Failed("the permission step did not finish".into());
            }
            Elevated::Done(code as i32)
        }
    }

    fn firewall_rule_exists(&mut self) -> bool {
        matches!(
            self.run_wait(
                &system32("netsh.exe"),
                &[
                    "advfirewall",
                    "firewall",
                    "show",
                    "rule",
                    "name=WindowBridge"
                ],
                Duration::from_secs(20),
            ),
            Ok(0)
        )
    }

    fn spawn(&mut self, exe: &Path, args: &[&str]) -> Result<(), String> {
        let mut c = std::process::Command::new(exe);
        c.args(args);
        if let Some(d) = exe.parent() {
            c.current_dir(d);
        }
        c.spawn().map(|_| ()).map_err(|e| e.to_string())
    }

    fn sleep(&mut self, d: Duration) {
        std::thread::sleep(d);
    }

    fn stop_processes(&mut self, exes: &[PathBuf]) -> usize {
        let want: Vec<String> = exes
            .iter()
            .map(|p| p.to_string_lossy().to_ascii_lowercase())
            .collect();
        let mut found = 0;
        unsafe {
            let me = GetCurrentProcessId();
            let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
                return 0;
            };
            let mut pe = PROCESSENTRY32W {
                dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
                ..Default::default()
            };
            let mut ok = Process32FirstW(snap, &mut pe).is_ok();
            while ok {
                if pe.th32ProcessID != me
                    && let Ok(h) = OpenProcess(
                        PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE | PROCESS_SYNCHRONIZE,
                        false,
                        pe.th32ProcessID,
                    )
                {
                    let mut buf = [0u16; 1024];
                    let mut len = buf.len() as u32;
                    if QueryFullProcessImageNameW(
                        h,
                        PROCESS_NAME_WIN32,
                        windows::core::PWSTR(buf.as_mut_ptr()),
                        &mut len,
                    )
                    .is_ok()
                    {
                        let path =
                            String::from_utf16_lossy(&buf[..len as usize]).to_ascii_lowercase();
                        if want.contains(&path) {
                            found += 1;
                            if TerminateProcess(h, 1).is_ok() {
                                WaitForSingleObject(h, 5000);
                            }
                        }
                    }
                    let _ = CloseHandle(h);
                }
                ok = Process32NextW(snap, &mut pe).is_ok();
            }
            let _ = CloseHandle(snap);
        }
        found
    }
}

/// Start `cmd /c` hidden to delete `file` after this process has exited (stage-2 self delete).
pub fn delete_self_later(file: &Path) {
    let cmd = system32("cmd.exe");
    let line = format!(
        "ping -n 3 127.0.0.1 >nul & del /f /q \"{}\"",
        file.display()
    );
    let _ = std::process::Command::new(cmd)
        .raw_arg("/c")
        .raw_arg(format!("\"{line}\""))
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();
}

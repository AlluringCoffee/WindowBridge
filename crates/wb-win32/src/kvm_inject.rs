//! Windows KVM target (`ROADMAP-universal.md §6-§7`, Phase 3 + Phase 4): injects incoming
//! [`wb_proto::KvmEvent`]s from a Linux or Windows controller onto this Windows desktop via
//! `SendInput`.
//!
//! Safety & loop-prevention:
//! * Every event synthesized by `SendInput` carries `LLMHF_INJECTED` / `LLKHF_INJECTED` in the OS,
//!   which [`crate::kvm_capture`] ignores (`LLMHF_ANY_INJECTED` / `LLKHF_ANY_INJECTED`), so running
//!   both controller hooks and target injection on the same Windows machine never loops.
//! * Held keys and mouse buttons are tracked and unconditionally released on `KvmEvent::Leave`,
//!   peer disconnect, or drop.
//! * Secure desktop / UAC prompts (`Winlogon` / `Default` desktop inaccessible without a SYSTEM
//!   service) are detected via `OpenInputDesktop` and surfaced as `secure_desktop == true` ("use
//!   the local keyboard").

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use wb_core::input_router::hid_key;
use wb_proto::{Button, KvmEvent};
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, DESKTOP_CONTROL_FLAGS, DESKTOP_HOOKCONTROL, OpenInputDesktop,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS, KEYBDINPUT,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, MAPVK_VK_TO_VSC, MOUSE_EVENT_FLAGS,
    MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
    MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN,
    MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN,
    MOUSEEVENTF_XUP, MOUSEINPUT, MapVirtualKeyW, SendInput, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
};

const XBUTTON1_DATA: u32 = 1;
const XBUTTON2_DATA: u32 = 2;

/// Virtual-desktop dimensions `(width, height)` in logical/physical pixels for `Control::KvmReady`.
pub fn virtual_desktop_size() -> (u32, u32) {
    // SAFETY: plain metric queries.
    unsafe {
        let w = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1) as u32;
        let h = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1) as u32;
        (w, h)
    }
}

/// True when the active input desktop is a secure desktop (UAC prompt or lock screen) that a
/// normal user-session process cannot inject into.
pub fn is_secure_desktop() -> bool {
    // SAFETY: if OpenInputDesktop succeeds, we close the returned HDESK immediately.
    unsafe {
        match OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_HOOKCONTROL) {
            Ok(h) => {
                let _ = CloseDesktop(h);
                false
            }
            Err(_) => true,
        }
    }
}

/// Pure `[0, span - 1]` -> `[0, 65535]` normalization for `MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK`.
pub fn normalize_abs(coord: i32, span: i32) -> i32 {
    let span = i64::from(span.max(1));
    if span <= 1 {
        return 0;
    }
    let c = i64::from(coord).clamp(0, span - 1);
    ((c * 65_535 + (span - 1) / 2) / (span - 1)).clamp(0, 65_535) as i32
}

struct TargetWorker {
    down_keys: HashSet<u16>,
    down_buttons: HashSet<Button>,
    secure_flag: Arc<AtomicBool>,
    remote_flag: Arc<AtomicBool>,
}

impl TargetWorker {
    fn send(inp: INPUT) -> bool {
        // SAFETY: single valid INPUT struct.
        unsafe { SendInput(&[inp], std::mem::size_of::<INPUT>() as i32) == 1 }
    }

    fn move_abs(&mut self, x: i32, y: i32) -> bool {
        // SAFETY: plain metric queries.
        let (w, h) = unsafe {
            (
                GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1),
                GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1),
            )
        };
        let nx = normalize_abs(x, w);
        let ny = normalize_abs(y, h);
        Self::send(INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: nx,
                    dy: ny,
                    mouseData: 0,
                    dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        })
    }

    fn button(&mut self, b: Button, pressed: bool) -> bool {
        let (flags, data): (MOUSE_EVENT_FLAGS, u32) = match (b, pressed) {
            (Button::Left, true) => (MOUSEEVENTF_LEFTDOWN, 0),
            (Button::Left, false) => (MOUSEEVENTF_LEFTUP, 0),
            (Button::Right, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
            (Button::Right, false) => (MOUSEEVENTF_RIGHTUP, 0),
            (Button::Middle, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
            (Button::Middle, false) => (MOUSEEVENTF_MIDDLEUP, 0),
            (Button::X1, true) => (MOUSEEVENTF_XDOWN, XBUTTON1_DATA),
            (Button::X1, false) => (MOUSEEVENTF_XUP, XBUTTON1_DATA),
            (Button::X2, true) => (MOUSEEVENTF_XDOWN, XBUTTON2_DATA),
            (Button::X2, false) => (MOUSEEVENTF_XUP, XBUTTON2_DATA),
        };
        let ok = Self::send(INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: 0,
                    dy: 0,
                    mouseData: data,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        });
        if pressed {
            self.down_buttons.insert(b);
        } else {
            self.down_buttons.remove(&b);
        }
        ok
    }

    fn wheel(&mut self, dx_v120: i32, dy_v120: i32) -> bool {
        let mut ok = true;
        if dy_v120 != 0 {
            ok &= Self::send(INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx: 0,
                        dy: 0,
                        mouseData: dy_v120 as u32,
                        dwFlags: MOUSEEVENTF_WHEEL,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            });
        }
        if dx_v120 != 0 {
            ok &= Self::send(INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx: 0,
                        dy: 0,
                        mouseData: dx_v120 as u32,
                        dwFlags: MOUSEEVENTF_HWHEEL,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            });
        }
        ok
    }

    fn key(&mut self, hid: u16, pressed: bool) -> bool {
        let Some(k) = hid_key(hid) else {
            return true;
        };
        // SAFETY: plain query.
        let scan = unsafe { MapVirtualKeyW(u32::from(k.vk), MAPVK_VK_TO_VSC) } as u16;
        let mut flags = KEYBD_EVENT_FLAGS(0);
        if k.extended {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        if !pressed {
            flags |= KEYEVENTF_KEYUP;
        }
        let ok = Self::send(INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(k.vk.into()),
                    wScan: scan,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        });
        if pressed {
            self.down_keys.insert(hid);
        } else {
            self.down_keys.remove(&hid);
        }
        ok
    }

    fn release_all(&mut self) {
        let keys: Vec<u16> = self.down_keys.drain().collect();
        let buttons: Vec<Button> = self.down_buttons.drain().collect();
        for hid in keys {
            let _ = self.key(hid, false);
        }
        for b in buttons {
            let _ = self.button(b, false);
        }
        self.remote_flag.store(false, Ordering::Relaxed);
    }

    fn apply(&mut self, ev: KvmEvent) {
        let ok = match ev {
            KvmEvent::Enter { x, y } => {
                self.remote_flag.store(true, Ordering::Relaxed);
                self.move_abs(x, y)
            }
            KvmEvent::Motion { x, y, .. } => self.move_abs(x, y),
            KvmEvent::Button { button, pressed } => self.button(button, pressed),
            KvmEvent::Wheel { dx_v120, dy_v120 } => self.wheel(dx_v120, dy_v120),
            KvmEvent::Key { hid_usage, pressed } => self.key(hid_usage, pressed),
            KvmEvent::Leave => {
                self.release_all();
                true
            }
        };
        if !ok {
            self.secure_flag
                .store(is_secure_desktop(), Ordering::Relaxed);
        } else {
            self.secure_flag.store(false, Ordering::Relaxed);
        }
    }
}

/// Dedicated worker thread applying incoming [`KvmEvent`]s via `SendInput`.
pub struct WinKvmTarget {
    tx: Option<mpsc::Sender<KvmEvent>>,
    secure: Arc<AtomicBool>,
    inbound_active: Arc<AtomicBool>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl WinKvmTarget {
    pub fn start() -> Result<Self, String> {
        let (tx, rx) = mpsc::channel::<KvmEvent>();
        let secure = Arc::new(AtomicBool::new(false));
        let inbound_active = Arc::new(AtomicBool::new(false));
        let sec = secure.clone();
        let act = inbound_active.clone();
        let join = std::thread::Builder::new()
            .name("wb-kvm-target".into())
            .spawn(move || {
                // SAFETY: thread-local DPI context.
                unsafe {
                    SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
                }
                let mut worker = TargetWorker {
                    down_keys: HashSet::new(),
                    down_buttons: HashSet::new(),
                    secure_flag: sec,
                    remote_flag: act,
                };
                while let Ok(ev) = rx.recv() {
                    worker.apply(ev);
                }
                worker.release_all();
            })
            .map_err(|e| format!("spawn WinKvmTarget: {e}"))?;
        Ok(Self {
            tx: Some(tx),
            secure,
            inbound_active,
            join: Some(join),
        })
    }

    pub fn inject(&self, ev: KvmEvent) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(ev);
        }
    }

    pub fn release_all(&self) {
        self.inject(KvmEvent::Leave);
    }

    pub fn is_secure_desktop(&self) -> bool {
        self.secure.load(Ordering::Relaxed)
    }

    pub fn is_inbound_active(&self) -> bool {
        self.inbound_active.load(Ordering::Relaxed)
    }
}

impl Drop for WinKvmTarget {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_abs_bounds() {
        assert_eq!(normalize_abs(0, 3840), 0);
        assert_eq!(normalize_abs(3839, 3840), 65_535);
        assert_eq!(normalize_abs(-50, 3840), 0);
        assert_eq!(normalize_abs(9999, 3840), 65_535);
        let mid = normalize_abs(1920, 3841);
        assert!((32_760..=32_775).contains(&mid), "mid = {mid}");
    }
}

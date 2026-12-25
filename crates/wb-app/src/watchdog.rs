//! Guardian ↔ agent watchdog in named shared memory (`03 §4`): the agent's main control loop
//! bumps `tick` every 250 ms and sets `clean_exit` before a deliberate exit; the guardian creates
//! the block, reads both and the agent pid. Name: `Local\WindowBridge-wd-<guardian pid>`.

use anyhow::{Context, Result, bail};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::SeqCst};
use windows::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_ALL_ACCESS, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile,
    OpenFileMappingW, PAGE_READWRITE, UnmapViewOfFile,
};
use windows::core::HSTRING;

const MAGIC: u32 = 0x5742_5744; // "WBWD"
const SIZE: usize = 4096;

/// Shared layout (all fields atomics; both processes are the same build).
#[repr(C)]
struct Block {
    magic: AtomicU32,
    agent_pid: AtomicU32,
    clean_exit: AtomicU32,
    _pad: AtomicU32,
    tick: AtomicU64,
    /// Wall clock (ms since the UNIX epoch) of the last tick, for logs.
    tick_unix_ms: AtomicU64,
}

pub struct Watchdog {
    map: HANDLE,
    view: MEMORY_MAPPED_VIEW_ADDRESS,
    name: String,
}

// SAFETY: the view is process-wide shared memory accessed only through atomics; the handle is
// a kernel handle usable from any thread.
unsafe impl Send for Watchdog {}
// SAFETY: as above.
unsafe impl Sync for Watchdog {}

impl Watchdog {
    pub fn name_for(guardian_pid: u32) -> String {
        format!(r"Local\WindowBridge-wd-{guardian_pid}")
    }

    /// Guardian side: create (or reuse) the block and reset it.
    pub fn create(name: &str) -> Result<Watchdog> {
        // SAFETY: page-file backed mapping; the security attributes are the defaults
        // (not inheritable).
        let map = unsafe {
            CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                None,
                PAGE_READWRITE,
                0,
                SIZE as u32,
                &HSTRING::from(name),
            )
        }
        .with_context(|| format!("CreateFileMappingW({name})"))?;
        let wd = Self::map(map, name)?;
        wd.reset();
        Ok(wd)
    }

    /// Agent side: open the guardian's block.
    pub fn open(name: &str) -> Result<Watchdog> {
        // SAFETY: plain open by name; not inheritable.
        let map = unsafe { OpenFileMappingW(FILE_MAP_ALL_ACCESS.0, false, &HSTRING::from(name)) }
            .with_context(|| format!("OpenFileMappingW({name})"))?;
        let wd = Self::map(map, name)?;
        if wd.block().magic.load(SeqCst) != MAGIC {
            bail!("watchdog {name}: bad magic");
        }
        Ok(wd)
    }

    fn map(map: HANDLE, name: &str) -> Result<Watchdog> {
        // SAFETY: `map` is a valid mapping handle of at least SIZE bytes.
        let view = unsafe { MapViewOfFile(map, FILE_MAP_ALL_ACCESS, 0, 0, SIZE) };
        if view.Value.is_null() {
            // SAFETY: closing our own handle.
            unsafe {
                let _ = CloseHandle(map);
            }
            bail!("MapViewOfFile({name}) failed");
        }
        Ok(Watchdog {
            map,
            view,
            name: name.to_owned(),
        })
    }

    fn block(&self) -> &Block {
        // SAFETY: the view is SIZE bytes, page aligned, zero-initialised by the OS and only ever
        // accessed through the atomics of `Block`; it lives as long as `self`.
        unsafe { &*(self.view.Value as *const Block) }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn reset(&self) {
        let b = self.block();
        b.agent_pid.store(0, SeqCst);
        b.clean_exit.store(0, SeqCst);
        b.tick.store(0, SeqCst);
        b.tick_unix_ms.store(0, SeqCst);
        b.magic.store(MAGIC, SeqCst);
    }

    pub fn tick(&self) {
        let b = self.block();
        b.tick.fetch_add(1, SeqCst);
        b.tick_unix_ms.store(crate::common::now_us() / 1000, SeqCst);
    }

    pub fn tick_value(&self) -> u64 {
        self.block().tick.load(SeqCst)
    }

    pub fn set_agent_pid(&self, pid: u32) {
        self.block().agent_pid.store(pid, SeqCst);
    }

    pub fn agent_pid(&self) -> u32 {
        self.block().agent_pid.load(SeqCst)
    }

    pub fn set_clean_exit(&self) {
        self.block().clean_exit.store(1, SeqCst);
    }

    pub fn clean_exit(&self) -> bool {
        self.block().clean_exit.load(SeqCst) != 0
    }
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        // SAFETY: unmapping/closing what `map` created.
        unsafe {
            let _ = UnmapViewOfFile(self.view);
            let _ = CloseHandle(self.map);
        }
    }
}

/// A named mutex held for the process lifetime: one agent / one guardian per state directory
/// (a second agent's startup sweep would otherwise restore the first agent's live leases).
pub fn single_instance(role: &str) -> Result<HANDLE> {
    let root = wb_core::journal::Journal::default_dir();
    let key = root.to_string_lossy().to_lowercase();
    // FNV-1a: stable across processes (unlike the std hasher).
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in key.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    let name = format!(r"Local\WindowBridge-{role}-{h:016x}");
    // SAFETY: plain named-mutex creation; the handle is intentionally kept open until exit.
    let m = unsafe {
        windows::Win32::System::Threading::CreateMutexW(None, false, &HSTRING::from(&name))
    }
    .with_context(|| format!("CreateMutexW({name})"))?;
    // SAFETY: plain query right after the call.
    let err = unsafe { windows::Win32::Foundation::GetLastError() };
    if err == windows::Win32::Foundation::ERROR_ALREADY_EXISTS {
        // SAFETY: our own handle.
        unsafe {
            let _ = CloseHandle(m);
        }
        bail!(
            "another {role} is already running for state dir {}",
            root.display()
        );
    }
    Ok(m)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn block_round_trip_between_two_mappings() {
        let name = format!(r"Local\WindowBridge-wd-test-{}", std::process::id());
        let g = Watchdog::create(&name).unwrap();
        let a = Watchdog::open(&name).unwrap();
        assert_eq!(g.tick_value(), 0);
        assert!(!g.clean_exit());
        a.set_agent_pid(4242);
        a.tick();
        a.tick();
        assert_eq!(g.tick_value(), 2);
        assert_eq!(g.agent_pid(), 4242);
        a.set_clean_exit();
        assert!(g.clean_exit());
        g.reset();
        assert_eq!(a.tick_value(), 0);
        assert!(!a.clean_exit());
        assert!(Watchdog::open(r"Local\WindowBridge-wd-test-does-not-exist").is_err());
    }
}

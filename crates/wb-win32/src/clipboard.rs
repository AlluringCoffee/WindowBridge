//! Windows clipboard text, for the shared clipboard (`--kvm`): a watcher thread with a hidden
//! message-only window that listens with `AddClipboardFormatListener`, reports new text and
//! writes the peer's text.
//!
//! Privacy: a clipboard that carries `ExcludeClipboardContentFromMonitorProcessing`, or
//! `CanIncludeInClipboardHistory` / `CanUploadToCloudClipboard` with a zero DWORD (password
//! managers set these), is never read: the sink only hears [`ClipEvent::Private`]. Nothing here
//! logs clipboard content.
//!
//! The window thread never runs a hook: clipboard access (retrying for about a second while
//! another program holds the clipboard, then one delayed retry through a window timer) happens
//! only here. A final failure is reported as [`ClipEvent::Failed`] (no payload).

use std::cell::Cell;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use wb_core::clipboard::{MAX_IMAGE_BYTES, is_png, is_private};
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::DataExchange::{
    AddClipboardFormatListener, CloseClipboard, EmptyClipboard, GetClipboardData,
    GetClipboardSequenceNumber, IsClipboardFormatAvailable, OpenClipboard,
    RegisterClipboardFormatW, RemoveClipboardFormatListener, SetClipboardData,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, HWND_MESSAGE,
    KillTimer, MSG, PostMessageW, PostQuitMessage, RegisterClassExW, SetTimer, TranslateMessage,
    WM_APP, WM_CLOSE, WM_DESTROY, WM_TIMER, WNDCLASSEXW, WS_POPUP,
};
use windows::core::{PCWSTR, w};

const CF_DIB: u32 = 8;
const CF_UNICODETEXT: u32 = 13;
const WM_CLIPBOARDUPDATE: u32 = 0x031D;
const WM_APPLY: u32 = WM_APP + 1;
/// About 300 ms in total (5 ms steps) while another program holds the clipboard.
const OPEN_TRIES: u32 = 60;
const OPEN_WAIT: Duration = Duration::from_millis(5);
/// Delayed retry (window timers) after `open` gave up.
const RETRY_DELAY_MS: u32 = 150;
const TIMER_APPLY: usize = 1;
const TIMER_READ: usize = 2;
/// A write that cannot open the clipboard is re-queued at most this many times.
const MAX_APPLY_REQUEUES: u32 = 6;

/// What the watcher reports.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClipEvent {
    /// The clipboard now holds this text.
    Text(String),
    /// The clipboard now holds this lossless PNG image.
    Image(Vec<u8>),
    /// A clipboard change that marks itself private: not read.
    Private,
    /// Reading or writing the clipboard failed for good (open / read / write). No payload.
    Failed,
}

enum PendingClip {
    Text(String),
    Image(Vec<u8>),
}

/// Receives events on the watcher thread; must not block.
pub type ClipSink = Arc<dyn Fn(ClipEvent) + Send + Sync>;

struct Shared {
    hwnd: AtomicIsize,
    /// The item to write next (latest wins).
    pending: Mutex<Option<PendingClip>>,
}

thread_local! {
    static SINK: std::cell::RefCell<Option<(ClipSink, Arc<Shared>)>> =
        const { std::cell::RefCell::new(None) };
    /// Sequence number right after our own write: that change is not reported.
    static OWN_SEQ: Cell<u32> = const { Cell::new(0) };
    /// Delayed retries already used by the current write / the current read.
    static APPLY_REQUEUES: Cell<u32> = const { Cell::new(0) };
    static READ_RETRIED: Cell<bool> = const { Cell::new(false) };
}

/// The running watcher; dropping it stops the thread.
pub struct ClipboardWatcher {
    shared: Arc<Shared>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl ClipboardWatcher {
    pub fn start(sink: ClipSink) -> Result<ClipboardWatcher, String> {
        let shared = Arc::new(Shared {
            hwnd: AtomicIsize::new(0),
            pending: Mutex::new(None),
        });
        let (tx, rx) = std::sync::mpsc::channel();
        let sh = shared.clone();
        let join = std::thread::Builder::new()
            .name("wb-clipboard".into())
            .spawn(move || thread_main(sink, sh, tx))
            .map_err(|e| format!("spawn clipboard thread: {e}"))?;
        match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => Ok(ClipboardWatcher {
                shared,
                join: Some(join),
            }),
            Ok(Err(e)) => {
                let _ = join.join();
                Err(e)
            }
            Err(_) => Err("the clipboard thread did not start within 5 s".into()),
        }
    }

    /// Put `text` on the clipboard (asynchronously, on the watcher thread).
    pub fn set_text(&self, text: String) {
        *self
            .shared
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(PendingClip::Text(text));
        self.post(WM_APPLY);
    }

    /// Put a lossless PNG image on the clipboard (`"PNG"` + `CF_DIB`, asynchronously).
    pub fn set_image(&self, png: Vec<u8>) {
        *self
            .shared
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(PendingClip::Image(png));
        self.post(WM_APPLY);
    }

    fn post(&self, msg: u32) {
        let h = self.shared.hwnd.load(Ordering::SeqCst);
        if h != 0 {
            // SAFETY: posting to a window of this process; failure (window gone) is harmless.
            unsafe {
                let _ = PostMessageW(Some(HWND(h as *mut _)), msg, WPARAM(0), LPARAM(0));
            }
        }
    }
}

impl Drop for ClipboardWatcher {
    fn drop(&mut self) {
        self.post(WM_CLOSE);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

fn thread_main(
    sink: ClipSink,
    shared: Arc<Shared>,
    ready: std::sync::mpsc::Sender<Result<(), String>>,
) {
    // SAFETY: plain window-class/window creation on this thread; every handle stays on it.
    unsafe {
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            hInstance: hinst.into(),
            lpszClassName: w!("WindowBridgeClipboard"),
            ..Default::default()
        };
        // Registering twice (a second watcher) fails harmlessly.
        let _ = RegisterClassExW(&wc);
        let hwnd = match CreateWindowExW(
            Default::default(),
            w!("WindowBridgeClipboard"),
            w!("WindowBridge clipboard"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(hinst.into()),
            None,
        ) {
            Ok(h) => h,
            Err(e) => {
                let _ = ready.send(Err(format!("CreateWindowExW: {e}")));
                return;
            }
        };
        if let Err(e) = AddClipboardFormatListener(hwnd) {
            let _ = DestroyWindow(hwnd);
            let _ = ready.send(Err(format!("AddClipboardFormatListener: {e}")));
            return;
        }
        SINK.with(|s| *s.borrow_mut() = Some((sink, shared.clone())));
        shared.hwnd.store(hwnd.0 as isize, Ordering::SeqCst);
        let _ = ready.send(Ok(()));
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        shared.hwnd.store(0, Ordering::SeqCst);
        SINK.with(|s| *s.borrow_mut() = None);
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_CLIPBOARDUPDATE => {
            // A new change supersedes a delayed re-read of the previous one.
            // SAFETY: our own window and timer id.
            unsafe {
                let _ = KillTimer(Some(hwnd), TIMER_READ);
            }
            READ_RETRIED.with(|c| c.set(false));
            on_update(hwnd);
            LRESULT(0)
        }
        WM_APPLY => {
            // A fresh write request: it gets its own retry budget.
            // SAFETY: our own window and timer id.
            unsafe {
                let _ = KillTimer(Some(hwnd), TIMER_APPLY);
            }
            APPLY_REQUEUES.with(|c| c.set(0));
            apply_pending(hwnd);
            LRESULT(0)
        }
        WM_TIMER => {
            // SAFETY: our own window and timer ids.
            unsafe {
                let _ = KillTimer(Some(hwnd), wp.0);
            }
            match wp.0 {
                TIMER_APPLY => apply_pending(hwnd),
                TIMER_READ => on_update(hwnd),
                _ => {}
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            // SAFETY: our own window, on its own thread.
            unsafe {
                let _ = RemoveClipboardFormatListener(hwnd);
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            // SAFETY: ends this thread's message loop.
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        // SAFETY: default handling of a message for our window.
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

/// Open the clipboard, retrying briefly while another program holds it.
fn open(hwnd: HWND) -> bool {
    for i in 0..OPEN_TRIES {
        // SAFETY: plain call; paired with `CloseClipboard` by the callers.
        if unsafe { OpenClipboard(Some(hwnd)) }.is_ok() {
            return true;
        }
        if i + 1 < OPEN_TRIES {
            std::thread::sleep(OPEN_WAIT);
        }
    }
    false
}

fn format_id(name: PCWSTR) -> u32 {
    // SAFETY: `name` is a NUL-terminated literal.
    unsafe { RegisterClipboardFormatW(name) }
}

/// The DWORD of a registered format, `None` when the format is absent or not a DWORD. The
/// clipboard must be open.
fn dword_of(fmt: u32) -> Option<u32> {
    // SAFETY: the clipboard is open; the handle is the clipboard's, locked only for the read.
    unsafe {
        if IsClipboardFormatAvailable(fmt).is_err() {
            return None;
        }
        let h = GetClipboardData(fmt).ok()?;
        let g = HGLOBAL(h.0);
        if GlobalSize(g) < 4 {
            return None;
        }
        let p = GlobalLock(g) as *const u32;
        if p.is_null() {
            return None;
        }
        let v = p.read_unaligned();
        let _ = GlobalUnlock(g);
        Some(v)
    }
}

fn format_present(fmt: u32) -> bool {
    // SAFETY: plain query.
    unsafe { IsClipboardFormatAvailable(fmt).is_ok() }
}

/// Trim any trailing padding after the PNG `IEND` chunk.
fn trim_png_iend(bytes: &[u8]) -> &[u8] {
    const IEND: [u8; 12] = [
        0x00, 0x00, 0x00, 0x00, b'I', b'E', b'N', b'D', 0xAE, 0x42, 0x60, 0x82,
    ];
    if let Some(pos) = bytes.windows(IEND.len()).position(|w| w == IEND) {
        &bytes[..pos + IEND.len()]
    } else {
        bytes
    }
}

/// Convert a Windows `CF_DIB` (`BITMAPINFOHEADER` + 24/32-bpp BGR/BGRA) into a lossless PNG.
pub(crate) fn dib_to_png(dib: &[u8]) -> Option<Vec<u8>> {
    if dib.len() < 40 {
        return None;
    }
    let bi_size = u32::from_le_bytes(dib[0..4].try_into().ok()?) as usize;
    let width_i32 = i32::from_le_bytes(dib[4..8].try_into().ok()?);
    let height_i32 = i32::from_le_bytes(dib[8..12].try_into().ok()?);
    let planes = u16::from_le_bytes(dib[12..14].try_into().ok()?);
    let bpp = u16::from_le_bytes(dib[14..16].try_into().ok()?);
    let compression = u32::from_le_bytes(dib[16..20].try_into().ok()?);
    let clr_used = u32::from_le_bytes(dib[32..36].try_into().ok()?) as usize;

    if bi_size < 40 || planes != 1 || !(bpp == 24 || bpp == 32) {
        return None;
    }
    if !(compression == 0 || compression == 3) {
        return None;
    }
    let w = u32::try_from(width_i32).ok()?;
    let h = height_i32.unsigned_abs();
    if w == 0 || h == 0 || w > 16384 || h > 16384 {
        return None;
    }
    let top_down = height_i32 < 0;
    let mut pix_off = bi_size;
    if bi_size == 40 && compression == 3 {
        pix_off = pix_off.checked_add(12)?;
    }
    if clr_used > 0 {
        pix_off = pix_off.checked_add(clr_used.checked_mul(4)?)?;
    }
    let stride = ((w as usize).checked_mul(usize::from(bpp))?.div_ceil(32)) * 4;
    let needed = pix_off.checked_add(stride.checked_mul(h as usize)?)?;
    if dib.len() < needed {
        return None;
    }
    let pixels = &dib[pix_off..];
    let mut rgba = vec![0u8; (w as usize) * (h as usize) * 4];
    let mut all_alpha_zero = bpp == 32;
    for y in 0..h as usize {
        let src_y = if top_down { y } else { h as usize - 1 - y };
        let src_row = &pixels[src_y * stride..src_y * stride + (w as usize) * usize::from(bpp / 8)];
        let dst_row = &mut rgba[y * (w as usize) * 4..(y + 1) * (w as usize) * 4];
        if bpp == 24 {
            for x in 0..w as usize {
                dst_row[x * 4] = src_row[x * 3 + 2];
                dst_row[x * 4 + 1] = src_row[x * 3 + 1];
                dst_row[x * 4 + 2] = src_row[x * 3];
                dst_row[x * 4 + 3] = 255;
            }
        } else {
            for x in 0..w as usize {
                let a = src_row[x * 4 + 3];
                if a != 0 {
                    all_alpha_zero = false;
                }
                dst_row[x * 4] = src_row[x * 4 + 2];
                dst_row[x * 4 + 1] = src_row[x * 4 + 1];
                dst_row[x * 4 + 2] = src_row[x * 4];
                dst_row[x * 4 + 3] = a;
            }
        }
    }
    if all_alpha_zero {
        for px in rgba.as_chunks_mut::<4>().0 {
            px[3] = 255;
        }
    }
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, w, h);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut writer = enc.write_header().ok()?;
        writer.write_image_data(&rgba).ok()?;
    }
    Some(out)
}

/// Convert a PNG byte stream into a bottom-up 32-bpp BGRA `CF_DIB` (`BITMAPINFOHEADER` + pixels).
pub(crate) fn png_to_dib(png_bytes: &[u8]) -> Option<Vec<u8>> {
    if !is_png(png_bytes) {
        return None;
    }
    let mut dec = png::Decoder::new(std::io::Cursor::new(png_bytes));
    dec.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = dec.read_info().ok()?;
    let info = reader.info();
    let (w, h) = (info.width, info.height);
    if w == 0 || h == 0 || w > 16384 || h > 16384 {
        return None;
    }
    let buf_size = reader.output_buffer_size()?;
    let mut raw = vec![0u8; buf_size];
    let out_info = reader.next_frame(&mut raw).ok()?;
    let samples = &raw[..out_info.buffer_size()];
    let row_bytes = (w as usize) * 4;
    let mut dib = Vec::with_capacity(40 + row_bytes * (h as usize));
    dib.extend_from_slice(&40u32.to_le_bytes()); // biSize
    dib.extend_from_slice(&(w as i32).to_le_bytes());
    dib.extend_from_slice(&(h as i32).to_le_bytes()); // positive = bottom-up
    dib.extend_from_slice(&1u16.to_le_bytes()); // biPlanes
    dib.extend_from_slice(&32u16.to_le_bytes()); // biBitCount
    dib.extend_from_slice(&0u32.to_le_bytes()); // biCompression = BI_RGB
    dib.extend_from_slice(&((row_bytes * h as usize) as u32).to_le_bytes());
    dib.extend_from_slice(&0i32.to_le_bytes());
    dib.extend_from_slice(&0i32.to_le_bytes());
    dib.extend_from_slice(&0u32.to_le_bytes());
    dib.extend_from_slice(&0u32.to_le_bytes());

    let step = match out_info.color_type {
        png::ColorType::Rgba => 4,
        png::ColorType::Rgb => 3,
        png::ColorType::GrayscaleAlpha => 2,
        png::ColorType::Grayscale => 1,
        _ => return None,
    };
    for y in (0..h as usize).rev() {
        let src_row = &samples[y * (w as usize) * step..(y + 1) * (w as usize) * step];
        for x in 0..w as usize {
            let (r, g, b, a) = match step {
                4 => (
                    src_row[x * 4],
                    src_row[x * 4 + 1],
                    src_row[x * 4 + 2],
                    src_row[x * 4 + 3],
                ),
                3 => (src_row[x * 3], src_row[x * 3 + 1], src_row[x * 3 + 2], 255),
                2 => {
                    let v = src_row[x * 2];
                    (v, v, v, src_row[x * 2 + 1])
                }
                _ => {
                    let v = src_row[x];
                    (v, v, v, 255)
                }
            };
            dib.extend_from_slice(&[b, g, r, a]);
        }
    }
    Some(dib)
}

/// With the clipboard open: copy raw bytes from `fmt` if present.
unsafe fn read_bytes_format(fmt: u32) -> Result<Option<Vec<u8>>, ()> {
    unsafe {
        if IsClipboardFormatAvailable(fmt).is_err() {
            return Ok(None);
        }
        let h = GetClipboardData(fmt).map_err(|_| ())?;
        let g = HGLOBAL(h.0);
        let sz = GlobalSize(g);
        if sz == 0 || sz > MAX_IMAGE_BYTES * 4 {
            return Ok(None);
        }
        let p = GlobalLock(g) as *const u8;
        if p.is_null() {
            return Err(());
        }
        let data = std::slice::from_raw_parts(p, sz).to_vec();
        let _ = GlobalUnlock(g);
        Ok(Some(data))
    }
}

/// With the clipboard open: the text/image, `Private`, nothing, or `Err` (present but unreadable).
fn read_open() -> Result<Option<ClipEvent>, ()> {
    let excluded = format_present(format_id(w!(
        "ExcludeClipboardContentFromMonitorProcessing"
    )));
    let history = dword_of(format_id(w!("CanIncludeInClipboardHistory")));
    let cloud = dword_of(format_id(w!("CanUploadToCloudClipboard")));
    if is_private(excluded, history, cloud) {
        return Ok(Some(ClipEvent::Private));
    }
    // SAFETY: the clipboard is open; handles are locked only while copying out.
    unsafe {
        if IsClipboardFormatAvailable(CF_UNICODETEXT).is_ok() {
            let h = GetClipboardData(CF_UNICODETEXT).map_err(|_| ())?;
            let g = HGLOBAL(h.0);
            let max = GlobalSize(g) / 2;
            let p = GlobalLock(g) as *const u16;
            if p.is_null() {
                return Err(());
            }
            let mut n = 0usize;
            while n < max && *p.add(n) != 0 {
                n += 1;
            }
            let text = String::from_utf16_lossy(std::slice::from_raw_parts(p, n));
            let _ = GlobalUnlock(g);
            return Ok(Some(ClipEvent::Text(text)));
        }
        for fmt in [format_id(w!("PNG")), format_id(w!("image/png"))] {
            if let Some(raw) = read_bytes_format(fmt)? {
                let trimmed = trim_png_iend(&raw);
                if is_png(trimmed) {
                    return Ok(Some(ClipEvent::Image(trimmed.to_vec())));
                }
            }
        }
        if let Some(dib) = read_bytes_format(CF_DIB)?
            && let Some(png) = dib_to_png(&dib)
        {
            return Ok(Some(ClipEvent::Image(png)));
        }
        Ok(None)
    }
}

fn report(ev: ClipEvent) {
    SINK.with(|s| {
        if let Some((sink, _)) = s.borrow().as_ref() {
            sink(ev);
        }
    });
}

fn on_update(hwnd: HWND) {
    // SAFETY: plain query.
    let seq = unsafe { GetClipboardSequenceNumber() };
    if OWN_SEQ.with(Cell::get) == seq {
        return; // our own write
    }
    let got = if open(hwnd) {
        let r = read_open();
        // SAFETY: opened above.
        unsafe {
            let _ = CloseClipboard();
        }
        r
    } else {
        Err(())
    };
    match got {
        Ok(Some(ev)) => report(ev),
        Ok(None) => {}
        Err(()) => {
            // One delayed re-read, then give up.
            if READ_RETRIED.with(|c| c.replace(true)) {
                READ_RETRIED.with(|c| c.set(false));
                report(ClipEvent::Failed);
            } else {
                // SAFETY: our own window; the timer is killed in `wndproc` when it fires.
                unsafe {
                    SetTimer(Some(hwnd), TIMER_READ, RETRY_DELAY_MS, None);
                }
            }
        }
    }
}

/// With the clipboard open: replace its content by `units` (NUL-terminated UTF-16).
fn write_open(units: &[u16]) -> bool {
    // SAFETY: the clipboard is open; on success the system owns the allocation, otherwise it is
    // freed here.
    unsafe {
        let _ = EmptyClipboard();
        let Ok(g) = GlobalAlloc(GMEM_MOVEABLE, units.len() * 2) else {
            return false;
        };
        let p = GlobalLock(g) as *mut u16;
        if p.is_null() {
            let _ = GlobalFree(Some(g));
            return false;
        }
        std::ptr::copy_nonoverlapping(units.as_ptr(), p, units.len());
        let _ = GlobalUnlock(g);
        if SetClipboardData(CF_UNICODETEXT, Some(HANDLE(g.0))).is_err() {
            let _ = GlobalFree(Some(g));
            return false;
        }
        true
    }
}

unsafe fn set_bytes_format(fmt: u32, data: &[u8]) -> bool {
    unsafe {
        let Ok(g) = GlobalAlloc(GMEM_MOVEABLE, data.len()) else {
            return false;
        };
        let p = GlobalLock(g) as *mut u8;
        if p.is_null() {
            let _ = GlobalFree(Some(g));
            return false;
        }
        std::ptr::copy_nonoverlapping(data.as_ptr(), p, data.len());
        let _ = GlobalUnlock(g);
        if SetClipboardData(fmt, Some(HANDLE(g.0))).is_err() {
            let _ = GlobalFree(Some(g));
            return false;
        }
        true
    }
}

/// With the clipboard open: replace its content by `png` (`"PNG"` + `CF_DIB`).
fn write_open_image(png: &[u8]) -> bool {
    unsafe {
        let _ = EmptyClipboard();
        let ok_png = set_bytes_format(format_id(w!("PNG")), png);
        let ok_dib = png_to_dib(png).is_some_and(|dib| set_bytes_format(CF_DIB, &dib));
        ok_png || ok_dib
    }
}

fn apply_pending(hwnd: HWND) {
    let Some(shared) = SINK.with(|s| s.borrow().as_ref().map(|(_, sh)| sh.clone())) else {
        return;
    };
    let item = shared
        .pending
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take();
    let Some(item) = item else { return };
    let ok = if open(hwnd) {
        let ok = match &item {
            PendingClip::Text(text) => {
                let mut units: Vec<u16> = text.encode_utf16().collect();
                units.push(0);
                write_open(&units)
            }
            PendingClip::Image(png) => write_open_image(png),
        };
        // SAFETY: opened above.
        unsafe {
            let _ = CloseClipboard();
            if ok {
                OWN_SEQ.with(|c| c.set(GetClipboardSequenceNumber()));
            }
        }
        ok
    } else {
        false
    };
    if ok {
        return;
    }
    if APPLY_REQUEUES.with(Cell::get) < MAX_APPLY_REQUEUES {
        APPLY_REQUEUES.with(|c| c.set(c.get() + 1));
        // Put the item back (a newer item that arrived meanwhile wins) and try again later.
        shared
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_or_insert(item);
        // SAFETY: our own window; the timer is killed in `wndproc` when it fires.
        unsafe {
            SetTimer(Some(hwnd), TIMER_APPLY, RETRY_DELAY_MS, None);
        }
    } else {
        APPLY_REQUEUES.with(|c| c.set(0));
        report(ClipEvent::Failed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn png_and_dib_round_trip_preserves_pixels_and_alpha() {
        let mut png_bytes = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut png_bytes, 2, 2);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut w = enc.write_header().unwrap();
            w.write_image_data(&[
                255, 0, 0, 255, // (0,0) red
                0, 255, 0, 128, // (1,0) semi-transparent green
                0, 0, 255, 255, // (0,1) blue
                255, 255, 0, 255, // (1,1) yellow
            ])
            .unwrap();
        }
        let dib = png_to_dib(&png_bytes).expect("png_to_dib");
        let rt_png = dib_to_png(&dib).expect("dib_to_png");
        let dec = png::Decoder::new(std::io::Cursor::new(&rt_png));
        let mut reader = dec.read_info().unwrap();
        let mut buf = vec![0u8; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut buf).unwrap();
        assert_eq!((info.width, info.height), (2, 2));
        assert_eq!(
            &buf[..16],
            &[
                255, 0, 0, 255, 0, 255, 0, 128, 0, 0, 255, 255, 255, 255, 0, 255
            ]
        );
    }

    #[test]
    fn gdi_all_zero_alpha_dib_normalizes_to_opaque() {
        let mut dib = Vec::new();
        dib.extend_from_slice(&40u32.to_le_bytes());
        dib.extend_from_slice(&1i32.to_le_bytes());
        dib.extend_from_slice(&(-1i32).to_le_bytes()); // top-down
        dib.extend_from_slice(&1u16.to_le_bytes());
        dib.extend_from_slice(&32u16.to_le_bytes());
        dib.extend_from_slice(&0u32.to_le_bytes());
        dib.extend_from_slice(&4u32.to_le_bytes());
        dib.extend_from_slice(&[0u8; 16]);
        dib.extend_from_slice(&[10, 20, 30, 0]); // BGR0
        let png = dib_to_png(&dib).expect("dib_to_png");
        let dec = png::Decoder::new(std::io::Cursor::new(&png));
        let mut reader = dec.read_info().unwrap();
        let mut buf = vec![0u8; reader.output_buffer_size().unwrap()];
        reader.next_frame(&mut buf).unwrap();
        assert_eq!(&buf[..4], &[30, 20, 10, 255]);
    }
}

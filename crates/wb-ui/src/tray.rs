//! System tray icon on Windows (`tray-icon`) and Linux (`org.kde.StatusNotifierItem` +
//! `com.canonical.dbusmenu` over `zbus`, pure Rust, MIT/Apache-2.0).
//!
//! On Linux, `Tray::start` checks that `org.kde.StatusNotifierWatcher` has an active owner on the
//! session bus (KDE Plasma, XFCE `xfce4-panel`, Cinnamon, MATE, Waybar, GNOME AppIndicator). If no
//! tray host is running (headless `--screenshot` or a bare WM without a tray), `Tray::start`
//! returns `None` so closing the window exits cleanly instead of hiding into nothing.

/// What the user asked for through the tray icon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayCmd {
    Open,
    ReturnAll,
    Quit,
}

/// Menu item labels (also used to map clicks back to commands).
const ITEMS: [(&str, TrayCmd); 3] = [
    ("Open WindowBridge", TrayCmd::Open),
    ("Bring all windows back", TrayCmd::ReturnAll),
    ("Quit", TrayCmd::Quit),
];

/// One-line tooltip for a status headline (the Windows tooltip limit is 127 characters).
pub fn tooltip_text(headline: &str) -> String {
    let t = format!("WindowBridge: {headline}");
    if t.chars().count() > 120 {
        let mut s: String = t.chars().take(119).collect();
        s.push('…');
        s
    } else {
        t
    }
}

/// Convert RGBA8 pixels into ARGB32 network-byte-order (`[A, R, G, B]`), the pixel format required
/// by `org.kde.StatusNotifierItem.IconPixmap`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn rgba_to_argb_network(rgba: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rgba.len());
    for px in rgba.as_chunks::<4>().0 {
        out.extend_from_slice(&[px[3], px[0], px[1], px[2]]);
    }
    out
}

#[cfg(windows)]
pub use imp::{Tray, run_windows_tray_host, signal_quit_event};

#[cfg(not(windows))]
#[allow(dead_code)]
pub fn signal_quit_event() {}

#[cfg(windows)]
mod imp {
    use super::{ITEMS, TrayCmd};
    use std::cell::RefCell;
    use std::sync::mpsc::{Receiver, channel};
    use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
    use tray_icon::{
        Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent,
    };

    pub struct Tray {
        icon: TrayIcon,
        rx: Receiver<TrayCmd>,
        last_tip: RefCell<String>,
    }

    impl Tray {
        /// Must run on the thread that owns the window's message loop (`App::new` does).
        /// `None` when the icon cannot be created.
        pub fn start(egui_ctx: egui::Context, icon: (Vec<u8>, u32, u32)) -> Option<Tray> {
            let (rgba, w, h) = icon;
            let icon = Icon::from_rgba(rgba, w, h).ok()?;
            let menu = Menu::new();
            let mut ids: Vec<(MenuId, TrayCmd)> = Vec::new();
            for (i, (label, cmd)) in ITEMS.iter().enumerate() {
                if i == ITEMS.len() - 1 {
                    menu.append(&PredefinedMenuItem::separator()).ok()?;
                }
                let item = MenuItem::new(*label, true, None);
                ids.push((item.id().clone(), *cmd));
                menu.append(&item).ok()?;
            }
            let tip = super::tooltip_text("starting");
            let icon = TrayIconBuilder::new()
                .with_icon(icon)
                .with_tooltip(&tip)
                .with_menu(Box::new(menu))
                .with_menu_on_left_click(false)
                .build()
                .ok()?;
            let (tx, rx) = channel();
            let (tx2, ctx2) = (tx.clone(), egui_ctx.clone());
            MenuEvent::set_event_handler(Some(move |e: MenuEvent| {
                if let Some((_, cmd)) = ids.iter().find(|(id, _)| *id == e.id) {
                    let _ = tx2.send(*cmd);
                    ctx2.request_repaint();
                }
            }));
            TrayIconEvent::set_event_handler(Some(move |e: TrayIconEvent| {
                if let TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                } = e
                {
                    let _ = tx.send(TrayCmd::Open);
                    egui_ctx.request_repaint();
                }
            }));
            Some(Tray {
                icon,
                rx,
                last_tip: RefCell::new(tip),
            })
        }

        /// Pending menu clicks (a left click on the icon counts as Open).
        pub fn poll(&self) -> Vec<TrayCmd> {
            self.rx.try_iter().collect()
        }

        /// Cheap when the text has not changed.
        pub fn set_tooltip(&self, text: &str) {
            let t = super::tooltip_text(text);
            if *self.last_tip.borrow() != t {
                let _ = self.icon.set_tooltip(Some(&t));
                *self.last_tip.borrow_mut() = t;
            }
        }
    }

    const SINGLETON_MUTEX: windows::core::PCWSTR =
        windows::core::w!("Local\\WindowBridge-UI-SingleInstance");
    const SHOW_EVENT: windows::core::PCWSTR =
        windows::core::w!("Local\\WindowBridge-UI-ShowWindow");
    const QUIT_EVENT: windows::core::PCWSTR = windows::core::w!("Local\\WindowBridge-UI-Quit");

    pub fn signal_quit_event() {
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::System::Threading::{EVENT_MODIFY_STATE, OpenEventW, SetEvent};
        unsafe {
            if let Ok(h) = OpenEventW(EVENT_MODIFY_STATE, false, QUIT_EVENT) {
                let _ = SetEvent(h);
                let _ = CloseHandle(h);
            }
        }
    }

    fn focus_existing_window() -> bool {
        use windows::Win32::UI::WindowsAndMessaging::{
            FindWindowW, SW_RESTORE, SetForegroundWindow, ShowWindow,
        };
        unsafe {
            if let Ok(hwnd) = FindWindowW(None, windows::core::w!("WindowBridge"))
                && !hwnd.0.is_null()
            {
                let _ = ShowWindow(hwnd, SW_RESTORE);
                let _ = SetForegroundWindow(hwnd);
                return true;
            }
        }
        false
    }

    /// Lightweight native Win32 tray host (~5 MB RAM, zero DX12/wgpu GPU handles while idle).
    /// Spawns `windowbridge-ui.exe --ui-window` on demand when the user opens the control panel.
    pub fn run_windows_tray_host(
        ctx: crate::engine::Ctx,
        autostart: bool,
        config_dir_arg: Option<std::path::PathBuf>,
    ) -> i32 {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Mutex};
        use std::time::Duration;
        use windows::Win32::Foundation::{
            CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, WAIT_OBJECT_0,
        };
        use windows::Win32::System::Threading::{
            CreateEventW, CreateMutexW, EVENT_MODIFY_STATE, OpenEventW, SetEvent,
        };
        use windows::Win32::UI::WindowsAndMessaging::{
            DispatchMessageW, MSG, MsgWaitForMultipleObjects, PM_REMOVE, PeekMessageW, QS_ALLINPUT,
            TranslateMessage,
        };

        // 1. Single-instance guard: if already running, wake its window (unless --autostart) and exit 0.
        let mutex_handle = unsafe { CreateMutexW(None, false, SINGLETON_MUTEX) };
        let Ok(mutex_handle) = mutex_handle else {
            return 1;
        };
        if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            unsafe {
                if !autostart && let Ok(ev) = OpenEventW(EVENT_MODIFY_STATE, false, SHOW_EVENT) {
                    let _ = SetEvent(ev);
                    let _ = CloseHandle(ev);
                }
                let _ = CloseHandle(mutex_handle);
            }
            return 0;
        }

        let show_ev = match unsafe { CreateEventW(None, false, false, SHOW_EVENT) } {
            Ok(h) => h,
            Err(_) => {
                unsafe {
                    let _ = CloseHandle(mutex_handle);
                }
                return 1;
            }
        };
        let quit_ev = match unsafe { CreateEventW(None, false, false, QUIT_EVENT) } {
            Ok(h) => h,
            Err(_) => {
                unsafe {
                    let _ = CloseHandle(show_ev);
                    let _ = CloseHandle(mutex_handle);
                }
                return 1;
            }
        };

        // 2. Build native tray icon (no egui/wgpu context needed).
        let (rgba, w, h) = crate::theme::icon_rgba();
        let Ok(icon_img) = Icon::from_rgba(rgba, w, h) else {
            unsafe {
                let _ = CloseHandle(quit_ev);
                let _ = CloseHandle(show_ev);
                let _ = CloseHandle(mutex_handle);
            }
            return 1;
        };
        let menu = Menu::new();
        let mut ids: Vec<(MenuId, TrayCmd)> = Vec::new();
        for (i, (label, cmd)) in ITEMS.iter().enumerate() {
            if i == ITEMS.len() - 1 {
                let _ = menu.append(&PredefinedMenuItem::separator());
            }
            let item = MenuItem::new(*label, true, None);
            ids.push((item.id().clone(), *cmd));
            let _ = menu.append(&item);
        }
        let initial_tip = super::tooltip_text("starting");
        let Ok(tray_icon) = TrayIconBuilder::new()
            .with_icon(icon_img)
            .with_tooltip(&initial_tip)
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .build()
        else {
            unsafe {
                let _ = CloseHandle(quit_ev);
                let _ = CloseHandle(show_ev);
                let _ = CloseHandle(mutex_handle);
            }
            return 1;
        };

        let (tx, rx) = channel();
        let tx2 = tx.clone();
        MenuEvent::set_event_handler(Some(move |e: MenuEvent| {
            if let Some((_, cmd)) = ids.iter().find(|(id, _)| *id == e.id) {
                let _ = tx2.send(*cmd);
            }
        }));
        TrayIconEvent::set_event_handler(Some(move |e: TrayIconEvent| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = e
            {
                let _ = tx.send(TrayCmd::Open);
            }
        }));

        // 3. Start engine on --autostart, and poll status in background for tray tooltip.
        let stop = Arc::new(AtomicBool::new(false));
        let tip_shared = Arc::new(Mutex::new(initial_tip.clone()));
        if autostart {
            let c = ctx.clone();
            std::thread::spawn(move || {
                let _ = crate::engine::start_engine(&c, Duration::from_secs(25));
            });
        }
        {
            let c = ctx.clone();
            let stop_p = stop.clone();
            let tip_p = tip_shared.clone();
            std::thread::spawn(move || {
                while !stop_p.load(Ordering::Relaxed) {
                    let st = crate::engine::poll_status(&c);
                    let line = super::tooltip_text(&st.headline(false));
                    *tip_p.lock().unwrap_or_else(|e| e.into_inner()) = line;
                    for _ in 0..50 {
                        if stop_p.load(Ordering::Relaxed) {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(100));
                    }
                }
            });
        }

        let mut child: Option<std::process::Child> = None;
        let spawn_or_focus = |child: &mut Option<std::process::Child>| {
            if let Some(c) = child.as_mut() {
                if c.try_wait().ok().flatten().is_none() {
                    let _ = focus_existing_window();
                    return;
                }
                *child = None;
            }
            if let Ok(exe) = std::env::current_exe() {
                let mut cmd = std::process::Command::new(exe);
                cmd.arg("--ui-window");
                if let Some(dir) = &config_dir_arg {
                    cmd.arg("--config-dir").arg(dir);
                }
                if let Ok(c) = cmd.spawn() {
                    *child = Some(c);
                }
            }
        };

        if !autostart {
            spawn_or_focus(&mut child);
        }

        let mut last_tip = initial_tip;
        let handles = [show_ev, quit_ev];
        let mut quitting = false;

        while !quitting {
            let wait =
                unsafe { MsgWaitForMultipleObjects(Some(&handles), false, 500, QS_ALLINPUT) };
            if wait == WAIT_OBJECT_0 {
                spawn_or_focus(&mut child);
            } else if wait.0 == WAIT_OBJECT_0.0 + 1 {
                quitting = true;
            }
            // Pump pending Win32 messages for tray_icon
            unsafe {
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            for cmd in rx.try_iter() {
                match cmd {
                    TrayCmd::Open => spawn_or_focus(&mut child),
                    TrayCmd::ReturnAll => {
                        let c = ctx.clone();
                        std::thread::spawn(move || {
                            let _ = crate::engine::return_windows(&c, None);
                        });
                    }
                    TrayCmd::Quit => quitting = true,
                }
            }
            let cur_tip = tip_shared.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if cur_tip != last_tip {
                let _ = tray_icon.set_tooltip(Some(&cur_tip));
                last_tip = cur_tip;
            }
        }

        stop.store(true, Ordering::Relaxed);
        if let Some(mut c) = child {
            let _ = c.kill();
            let _ = c.wait();
        }
        drop(tray_icon);
        unsafe {
            let _ = CloseHandle(quit_ev);
            let _ = CloseHandle(show_ev);
            let _ = CloseHandle(mutex_handle);
        }
        0
    }
}

#[cfg(target_os = "linux")]
pub use linux_sni::Tray;

#[cfg(target_os = "linux")]
mod linux_sni {
    use super::{ITEMS, TrayCmd, rgba_to_argb_network, tooltip_text};
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::sync::mpsc::{Receiver, Sender, channel};
    use std::sync::{Arc, Mutex};
    use tokio::sync::watch;
    use zbus::object_server::SignalEmitter;
    use zbus::{OwnedObjectPath, OwnedVariant, Variant};

    const SNI_PATH: &str = "/StatusNotifierItem";
    const MENU_PATH: &str = "/MenuBar";
    const WATCHER: &str = "org.kde.StatusNotifierWatcher";

    type Pixmap = Vec<(i32, i32, Vec<u8>)>;
    type MenuLayout = (i32, HashMap<String, OwnedVariant>, Vec<OwnedVariant>);

    struct SniItem {
        tx: Sender<TrayCmd>,
        ctx: egui::Context,
        pixmap: Pixmap,
        tip: Arc<Mutex<String>>,
    }

    impl SniItem {
        fn emit_cmd(&self, cmd: TrayCmd) {
            let _ = self.tx.send(cmd);
            self.ctx.request_repaint();
        }
    }

    #[zbus::interface(name = "org.kde.StatusNotifierItem")]
    impl SniItem {
        #[zbus(property)]
        fn category(&self) -> &'static str {
            "ApplicationStatus"
        }

        #[zbus(property)]
        fn id(&self) -> &'static str {
            "windowbridge"
        }

        #[zbus(property)]
        fn title(&self) -> &'static str {
            "WindowBridge"
        }

        #[zbus(property)]
        fn status(&self) -> &'static str {
            "Active"
        }

        #[zbus(property)]
        fn icon_name(&self) -> &'static str {
            "windowbridge"
        }

        #[zbus(property)]
        fn icon_pixmap(&self) -> Pixmap {
            self.pixmap.clone()
        }

        #[zbus(property)]
        fn item_is_menu(&self) -> bool {
            false
        }

        #[zbus(property)]
        fn menu(&self) -> OwnedObjectPath {
            OwnedObjectPath::try_from(MENU_PATH).unwrap()
        }

        #[zbus(property)]
        fn tool_tip(&self) -> (String, Pixmap, String, String) {
            let t = self.tip.lock().unwrap_or_else(|e| e.into_inner()).clone();
            (String::new(), Vec::new(), t, String::new())
        }

        fn activate(&self, _x: i32, _y: i32) {
            self.emit_cmd(TrayCmd::Open);
        }

        fn context_menu(&self, _x: i32, _y: i32) {
            self.emit_cmd(TrayCmd::Open);
        }

        fn secondary_activate(&self, _x: i32, _y: i32) {
            self.emit_cmd(TrayCmd::ReturnAll);
        }

        fn scroll(&self, _delta: i32, _orientation: &str) {}

        #[zbus(signal)]
        async fn new_tool_tip(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
    }

    struct DbusMenu {
        tx: Sender<TrayCmd>,
        ctx: egui::Context,
    }

    fn prop_str(s: &str) -> OwnedVariant {
        OwnedVariant::try_from(Variant::from(s)).unwrap()
    }

    fn prop_bool(b: bool) -> OwnedVariant {
        OwnedVariant::from(b)
    }

    fn menu_item_props(id: i32) -> HashMap<String, OwnedVariant> {
        let mut m = HashMap::new();
        match id {
            0 => {
                m.insert("children-display".into(), prop_str("submenu"));
            }
            1 => {
                m.insert("label".into(), prop_str(ITEMS[0].0));
                m.insert("enabled".into(), prop_bool(true));
                m.insert("visible".into(), prop_bool(true));
            }
            2 => {
                m.insert("label".into(), prop_str(ITEMS[1].0));
                m.insert("enabled".into(), prop_bool(true));
                m.insert("visible".into(), prop_bool(true));
            }
            3 => {
                m.insert("type".into(), prop_str("separator"));
                m.insert("visible".into(), prop_bool(true));
            }
            4 => {
                m.insert("label".into(), prop_str(ITEMS[2].0));
                m.insert("enabled".into(), prop_bool(true));
                m.insert("visible".into(), prop_bool(true));
            }
            _ => {}
        }
        m
    }

    #[zbus::interface(name = "com.canonical.dbusmenu")]
    impl DbusMenu {
        #[zbus(property)]
        fn version(&self) -> u32 {
            3
        }

        #[zbus(property)]
        fn status(&self) -> &'static str {
            "normal"
        }

        fn get_layout(
            &self,
            parent_id: i32,
            _recursion_depth: i32,
            _property_names: Vec<String>,
        ) -> (u32, MenuLayout) {
            let children = if parent_id == 0 {
                [1, 2, 3, 4]
                    .into_iter()
                    .filter_map(|cid| {
                        let node: MenuLayout = (cid, menu_item_props(cid), Vec::new());
                        OwnedVariant::try_from(Variant::from(node)).ok()
                    })
                    .collect()
            } else {
                Vec::new()
            };
            (1, (parent_id, menu_item_props(parent_id), children))
        }

        fn get_group_properties(
            &self,
            ids: Vec<i32>,
            _property_names: Vec<String>,
        ) -> Vec<(i32, HashMap<String, OwnedVariant>)> {
            ids.into_iter()
                .map(|id| (id, menu_item_props(id)))
                .collect()
        }

        fn get_property(&self, id: i32, name: &str) -> OwnedVariant {
            menu_item_props(id)
                .remove(name)
                .unwrap_or_else(|| prop_str(""))
        }

        fn event(&self, id: i32, event_id: &str, _data: Variant<'_>, _timestamp: u32) {
            if event_id != "clicked" {
                return;
            }
            let cmd = match id {
                1 => Some(TrayCmd::Open),
                2 => Some(TrayCmd::ReturnAll),
                4 => Some(TrayCmd::Quit),
                _ => None,
            };
            if let Some(c) = cmd {
                let _ = self.tx.send(c);
                self.ctx.request_repaint();
            }
        }

        fn event_group(&self, events: Vec<(i32, String, Variant<'_>, u32)>) -> Vec<i32> {
            for (id, ev, data, ts) in events {
                self.event(id, &ev, data, ts);
            }
            Vec::new()
        }

        fn about_to_show(&self, _id: i32) -> bool {
            false
        }

        fn about_to_show_group(&self, _ids: Vec<i32>) -> (Vec<i32>, Vec<i32>) {
            (Vec::new(), Vec::new())
        }
    }

    pub struct Tray {
        rx: Receiver<TrayCmd>,
        tip: Arc<Mutex<String>>,
        tip_notify: watch::Sender<String>,
        _stop: tokio::sync::oneshot::Sender<()>,
        last_tip: RefCell<String>,
    }

    impl Tray {
        pub fn start(egui_ctx: egui::Context, icon: (Vec<u8>, u32, u32)) -> Option<Tray> {
            let (rgba, w, h) = icon;
            let argb = rgba_to_argb_network(&rgba);
            let pixmap = vec![(w as i32, h as i32, argb)];
            let initial_tip = tooltip_text("starting");
            let tip = Arc::new(Mutex::new(initial_tip.clone()));
            let (tx, rx) = channel();
            let (tip_tx, mut tip_rx) = watch::channel(initial_tip.clone());
            let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel::<()>();
            let (ready_tx, ready_rx) = channel::<bool>();

            let tip_bg = tip.clone();
            std::thread::Builder::new()
                .name("wb-ui-tray".into())
                .spawn(move || {
                    let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                    else {
                        let _ = ready_tx.send(false);
                        return;
                    };
                    rt.block_on(async move {
                        let item = SniItem {
                            tx: tx.clone(),
                            ctx: egui_ctx.clone(),
                            pixmap,
                            tip: tip_bg,
                        };
                        let menu = DbusMenu { tx, ctx: egui_ctx };
                        let Ok(conn) = zbus::connection::Builder::session()
                            .serve_at(SNI_PATH, item)
                            .serve_at(MENU_PATH, menu)
                            .build()
                            .await
                        else {
                            let _ = ready_tx.send(false);
                            return;
                        };
                        // Check that a tray watcher actually exists on this desktop session.
                        let has_watcher = conn
                            .call_method(
                                Some("org.freedesktop.DBus"),
                                "/org/freedesktop/DBus",
                                Some("org.freedesktop.DBus"),
                                "NameHasOwner",
                                &WATCHER,
                            )
                            .await
                            .ok()
                            .and_then(|m| m.body().deserialize::<bool>().ok())
                            .unwrap_or(false);
                        if !has_watcher {
                            let _ = ready_tx.send(false);
                            return;
                        }
                        let well_known =
                            format!("org.kde.StatusNotifierItem-{}-1", std::process::id());
                        let svc_name = if conn.request_name(well_known.as_str()).await.is_ok() {
                            well_known
                        } else {
                            match conn.unique_name() {
                                Some(u) => u.to_string(),
                                None => {
                                    let _ = ready_tx.send(false);
                                    return;
                                }
                            }
                        };
                        let registered = conn
                            .call_method(
                                Some(WATCHER),
                                "/StatusNotifierWatcher",
                                Some(WATCHER),
                                "RegisterStatusNotifierItem",
                                &svc_name.as_str(),
                            )
                            .await
                            .is_ok();
                        let _ = ready_tx.send(registered);
                        if !registered {
                            return;
                        }
                        loop {
                            tokio::select! {
                                ch = tip_rx.changed() => {
                                    if ch.is_err() {
                                        break;
                                    }
                                    if let Ok(iface) = conn.object_server().interface::<_, SniItem>(SNI_PATH).await {
                                        let _ = SniItem::new_tool_tip(iface.signal_emitter()).await;
                                    }
                                }
                                _ = &mut stop_rx => break,
                            }
                        }
                    });
                })
                .ok()?;

            let ok = ready_rx
                .recv_timeout(std::time::Duration::from_millis(1500))
                .unwrap_or(false);
            if !ok {
                return None;
            }
            Some(Tray {
                rx,
                tip,
                tip_notify: tip_tx,
                _stop: stop_tx,
                last_tip: RefCell::new(initial_tip),
            })
        }

        pub fn poll(&self) -> Vec<TrayCmd> {
            self.rx.try_iter().collect()
        }

        pub fn set_tooltip(&self, text: &str) {
            let t = tooltip_text(text);
            if *self.last_tip.borrow() != t {
                *self.tip.lock().unwrap_or_else(|e| e.into_inner()) = t.clone();
                let _ = self.tip_notify.send(t.clone());
                *self.last_tip.borrow_mut() = t;
            }
        }
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
pub use none::Tray;

#[cfg(not(any(windows, target_os = "linux")))]
mod none {
    use super::TrayCmd;

    pub struct Tray;

    impl Tray {
        pub fn start(_egui_ctx: egui::Context, _icon: (Vec<u8>, u32, u32)) -> Option<Tray> {
            None
        }
        pub fn poll(&self) -> Vec<TrayCmd> {
            Vec::new()
        }
        pub fn set_tooltip(&self, _text: &str) {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tooltip_is_prefixed_and_short() {
        assert_eq!(
            tooltip_text("Connected to linux-ai"),
            "WindowBridge: Connected to linux-ai"
        );
        let long = "x".repeat(300);
        assert!(tooltip_text(&long).chars().count() <= 120);
    }

    #[test]
    fn rgba_converts_to_network_argb() {
        assert_eq!(
            rgba_to_argb_network(&[10, 20, 30, 255, 1, 2, 3, 128]),
            vec![255, 10, 20, 30, 128, 1, 2, 3]
        );
    }

    #[test]
    fn menu_has_the_three_commands_and_no_pause() {
        let cmds: Vec<_> = ITEMS.iter().map(|(_, c)| *c).collect();
        assert_eq!(cmds, [TrayCmd::Open, TrayCmd::ReturnAll, TrayCmd::Quit]);
        assert!(ITEMS.iter().all(|(l, _)| !l.contains("Pause")));
    }
}

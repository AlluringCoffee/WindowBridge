//! The Setup page: this computer, the paired computers, the interactive 2D screen map editor
//! (up to 8 computers, Identify flash, per-computer sharing switches, dead corners & crossing
//! push), and the hotkey / video / sharing / startup settings + custom key recorder.

use super::*;
use crate::config::Problems;
use wb_core::hotkeys::{HotkeyBinding, KeyChord, default_bindings, detect_conflicts};
use wb_core::map::{MapNode, SNAP_DIST_PX, snap_position};
use wb_proto::DeskNodeWire;

#[derive(Default)]
pub(super) struct MapEditor {
    pub loaded: bool,
    pub loading: bool,
    pub dirty: bool,
    pub nodes: Vec<MapNode>,
    pub dead_corners_px: u32,
    pub crossing_delay_ms: u32,
    pub dragging_id: Option<String>,
    pub drag_origin: egui::Pos2,
    pub drag_node_start: (i32, i32),
    pub selected_id: Option<String>,
    pub hotkeys: Vec<HotkeyBinding>,
    pub hotkeys_open: bool,
    pub hotkeys_dirty: bool,
    pub recording_idx: Option<usize>,
}

impl MapEditor {
    pub fn apply_loaded(&mut self, v: &serde_json::Value) {
        self.loaded = true;
        if !self.dirty {
            if let Some(arr) = v.get("nodes")
                && let Ok(parsed) = serde_json::from_value::<Vec<MapNode>>(arr.clone())
            {
                self.nodes = parsed;
            }
            self.dead_corners_px = v
                .get("dead_corners_px")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0) as u32;
            self.crossing_delay_ms = v
                .get("crossing_delay_ms")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0) as u32;
        }
        if !self.hotkeys_dirty
            && let Some(arr) = v.get("hotkeys")
            && let Ok(parsed) = serde_json::from_value::<Vec<HotkeyBinding>>(arr.clone())
            && !parsed.is_empty()
        {
            self.hotkeys = parsed;
        }
    }

    pub fn ensure_demo_or_fallback(
        &mut self,
        me_id: &str,
        members: &[Member],
        mods: wb_proto::Mods,
    ) {
        if self.nodes.is_empty() && !me_id.is_empty() {
            let mut out = vec![MapNode {
                device_id: me_id.to_string(),
                slot: 1,
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                accept_input: true,
                accept_windows: true,
                share_clipboard: true,
            }];
            for (idx, m) in members.iter().enumerate() {
                let slot = u8::try_from((idx + 2).min(8)).unwrap_or(8);
                let x = match m.side {
                    Placement::Left => -1920,
                    Placement::Right => 1920,
                    Placement::None => (idx as i32) * 2000,
                };
                let y = if m.side == Placement::None { 1200 } else { 0 };
                out.push(MapNode {
                    device_id: m.device_id.clone(),
                    slot,
                    x,
                    y,
                    width: 1920,
                    height: 1080,
                    accept_input: true,
                    accept_windows: true,
                    share_clipboard: true,
                });
            }
            self.nodes = out;
        }
        if self.hotkeys.is_empty() {
            self.hotkeys = default_bindings(mods);
        }
    }

    pub fn wire_nodes(&self) -> Vec<DeskNodeWire> {
        self.nodes
            .iter()
            .map(|n| DeskNodeWire {
                device_id: n.device_id.clone(),
                x: n.x,
                y: n.y,
                width: n.width,
                height: n.height,
                accept_input: n.accept_input,
                accept_windows: n.accept_windows,
                share_clipboard: n.share_clipboard,
            })
            .collect()
    }
}

fn form_mods_to_proto(m: crate::config::Mods) -> wb_proto::Mods {
    let mut out = wb_proto::Mods::empty();
    if m.win {
        out |= wb_proto::Mods::META;
    }
    if m.ctrl {
        out |= wb_proto::Mods::CTRL;
    }
    if m.alt {
        out |= wb_proto::Mods::ALT;
    }
    if m.shift {
        out |= wb_proto::Mods::SHIFT;
    }
    out
}

fn egui_key_to_hid(k: egui::Key) -> Option<u16> {
    use egui::Key::*;
    Some(match k {
        ArrowLeft => 0x50,
        ArrowRight => 0x4F,
        ArrowUp => 0x52,
        ArrowDown => 0x51,
        Home => 0x4A,
        End => 0x4D,
        PageUp => 0x4B,
        PageDown => 0x4E,
        Backspace => 0x2A,
        Tab => 0x2B,
        Enter => 0x28,
        Escape => 0x29,
        Space => 0x2C,
        Delete => 0x4C,
        Num1 => 0x1E,
        Num2 => 0x1F,
        Num3 => 0x20,
        Num4 => 0x21,
        Num5 => 0x22,
        Num6 => 0x23,
        Num7 => 0x24,
        Num8 => 0x25,
        Num9 => 0x26,
        Num0 => 0x27,
        A => 0x04,
        B => 0x05,
        C => 0x06,
        D => 0x07,
        E => 0x08,
        F => 0x09,
        G => 0x0A,
        H => 0x0B,
        I => 0x0C,
        J => 0x0D,
        K => 0x0E,
        L => 0x0F,
        M => 0x10,
        N => 0x11,
        O => 0x12,
        P => 0x13,
        Q => 0x14,
        R => 0x15,
        S => 0x16,
        T => 0x17,
        U => 0x18,
        V => 0x19,
        W => 0x1A,
        X => 0x1B,
        Y => 0x1C,
        Z => 0x1D,
        F1 => 0x3A,
        F2 => 0x3B,
        F3 => 0x3C,
        F4 => 0x3D,
        F5 => 0x3E,
        F6 => 0x3F,
        F7 => 0x40,
        F8 => 0x41,
        F9 => 0x42,
        F10 => 0x43,
        F11 => 0x44,
        F12 => 0x45,
        _ => return None,
    })
}

impl App {
    /// Can commands that change the computers (`rename`, `set-side`, `forget`) be sent right now?
    fn can_edit_computers(&self) -> bool {
        self.dry || (self.status().running && !self.testbed_running)
    }

    pub(super) fn page_setup(&mut self, ui: &mut egui::Ui) {
        theme::heading(ui, "Setup");
        if let Some(e) = &self.config_error {
            ui.label(RichText::new(e).color(theme::BAD));
        }
        self.resume_banner(ui);
        let can_edit = self.can_edit_computers();

        if can_edit && !self.dry && !self.map_ed.loaded && !self.map_ed.loading {
            self.map_ed.loading = true;
            let c = ui.ctx().clone();
            self.bg(&c, |ctx| Msg::MapLoaded(engine::get_map(ctx)));
        }

        // ------------------------------------------------ this computer
        theme::subheading(ui, "This computer");
        if !self.name_dirty {
            self.name_edit = self.me_name();
        }
        theme::card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(theme::muted("Name (other computers see this)"));
            ui.horizontal(|ui| {
                let r = ui.add(
                    egui::TextEdit::singleline(&mut self.name_edit)
                        .desired_width(280.0)
                        .char_limit(63),
                );
                if r.changed() {
                    self.name_dirty = true;
                }
                let name = self.name_edit.trim().to_string();
                let ok = can_edit && self.name_dirty && !name.is_empty() && self.busy.is_none();
                if ui
                    .add_enabled(ok, theme::secondary_button("Save name"))
                    .clicked()
                {
                    let c = ui.ctx().clone();
                    self.busy = Some("Saving...");
                    self.bg(&c, move |ctx| Msg::Renamed(engine::rename(ctx, &name)));
                }
            });
            if !can_edit {
                ui.label(theme::muted(
                    "Press Start on the Home page to change the name.",
                ));
            }
            let c = ui.ctx().clone();
            let open = self.adv_open;
            let r = egui::CollapsingHeader::new("Advanced details")
                .open(Some(open))
                .show(ui, |ui| {
                    let me = self.me();
                    let id = me.as_ref().map(|m| m.device_id.clone()).unwrap_or_default();
                    let fp = me
                        .as_ref()
                        .map(|m| m.fingerprint.clone())
                        .filter(|f| !f.is_empty())
                        .or_else(|| self.this_fp.clone());
                    ui.label(theme::muted(
                        "Read-only. You never need to type these; they are for troubleshooting.",
                    ));
                    ui.label(theme::muted("Device id"));
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(if id.is_empty() { "-" } else { &id })
                                .monospace()
                                .size(13.0),
                        );
                        if !id.is_empty() && ui.small_button("Copy").clicked() {
                            c.copy_text(id.clone());
                            self.notice = Some(("Device id copied.".into(), true));
                        }
                    });
                    ui.label(theme::muted("Fingerprint"));
                    match fp {
                        Some(fp) => {
                            ui.label(RichText::new(&fp).monospace().size(13.0));
                            if ui.small_button("Copy fingerprint").clicked() {
                                c.copy_text(fp);
                                self.notice = Some(("Fingerprint copied.".into(), true));
                            }
                        }
                        None => {
                            ui.label(theme::muted("Reading this computer's fingerprint..."));
                        }
                    }
                });
            if r.header_response.clicked() {
                self.adv_open = !self.adv_open;
            }
        });

        // ------------------------------------------------ computers
        theme::subheading(ui, "Computers");
        let members = self.members();
        theme::card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            if members.is_empty() {
                ui.label("No other computer is paired yet.");
            }
            for (i, m) in members.iter().enumerate() {
                if i > 0 {
                    ui.separator();
                }
                self.member_row(ui, m, can_edit);
            }
            if !members.is_empty() && !can_edit {
                ui.label(theme::muted(
                    "Press Start on the Home page to change these.",
                ));
            }
            ui.add_space(4.0);
            if ui.add(theme::primary_button("Add a computer")).clicked() {
                self.open_wizard(Step::Find);
            }
        });

        // ------------------------------------------------ 2D screen map
        if !members.is_empty() {
            self.screen_map_card(ui, &members, can_edit);
        }

        self.settings_cards(ui, can_edit);
    }

    fn screen_map_card(&mut self, ui: &mut egui::Ui, members: &[Member], can_edit: bool) {
        let me_id = self
            .me()
            .map(|m| m.device_id)
            .or_else(|| {
                self.this_fp
                    .as_deref()
                    .and_then(|fp| fp.get(..16))
                    .map(str::to_string)
            })
            .unwrap_or_else(|| "0000000000000000".into());
        let me_name = self.me_name();
        self.map_ed
            .ensure_demo_or_fallback(&me_id, members, form_mods_to_proto(self.form.mods));

        theme::subheading(ui, "2D Screen Map (drag screens to match your desk)");
        theme::card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(theme::muted(
                "Drag any screen box so touching edges match your physical desk (left, right, above, below or L-shaped, up to 8 computers).",
            ));
            ui.add_space(4.0);

            let canvas_w = ui.available_width().max(320.0);
            let canvas_h = 210.0;
            let (rect, _) = ui.allocate_exact_size(
                egui::vec2(canvas_w, canvas_h),
                egui::Sense::hover(),
            );
            let painter = ui.painter_at(rect);
            painter.rect_filled(rect, egui::CornerRadius::same(8), theme::BG);

            // Compute bounding box of all map nodes to scale onto the canvas cleanly.
            let (mut min_x, mut min_y, mut max_x, mut max_y) = (-2200i32, -1300i32, 4200i32, 2300i32);
            for n in &self.map_ed.nodes {
                min_x = min_x.min(n.x - 400);
                min_y = min_y.min(n.y - 400);
                max_x = max_x.max(n.right() + 400);
                max_y = max_y.max(n.bottom() + 400);
            }
            let span_x = (max_x - min_x).max(1) as f32;
            let span_y = (max_y - min_y).max(1) as f32;
            let scale = ((canvas_w - 24.0) / span_x)
                .min((canvas_h - 24.0) / span_y)
                .max(0.01);
            let ox = rect.center().x - ((min_x + max_x) as f32 * 0.5) * scale;
            let oy = rect.center().y - ((min_y + max_y) as f32 * 0.5) * scale;

            let mut drag_update: Option<(usize, i32, i32)> = None;
            for (idx, n) in self.map_ed.nodes.iter().enumerate() {
                let r = egui::Rect::from_min_size(
                    egui::pos2(ox + n.x as f32 * scale, oy + n.y as f32 * scale),
                    egui::vec2((n.w() as f32 * scale).max(48.0), (n.h() as f32 * scale).max(32.0)),
                );
                let is_me = n.device_id.eq_ignore_ascii_case(&me_id);
                let name = if is_me {
                    me_name.clone()
                } else {
                    members
                        .iter()
                        .find(|m| m.device_id.eq_ignore_ascii_case(&n.device_id))
                        .map(|m| m.name.clone())
                        .unwrap_or_else(|| n.device_id.clone())
                };
                let selected = self
                    .map_ed
                    .selected_id
                    .as_deref()
                    .is_some_and(|s| s.eq_ignore_ascii_case(&n.device_id));
                let fill = if is_me {
                    egui::Color32::from_rgb(38, 84, 145)
                } else if selected {
                    egui::Color32::from_rgb(56, 112, 82)
                } else {
                    egui::Color32::from_rgb(55, 62, 74)
                };
                let id = ui.scope_id().with(("map_node", &n.device_id));
                let resp = ui.interact(r, id, egui::Sense::click_and_drag());
                if resp.clicked() {
                    self.map_ed.selected_id = Some(n.device_id.clone());
                }
                if can_edit && resp.drag_started() {
                    self.map_ed.selected_id = Some(n.device_id.clone());
                    self.map_ed.dragging_id = Some(n.device_id.clone());
                    self.map_ed.drag_origin = resp.interact_pointer_pos().unwrap_or(r.center());
                    self.map_ed.drag_node_start = (n.x, n.y);
                }
                if can_edit
                    && resp.dragged()
                    && self
                        .map_ed
                        .dragging_id
                        .as_deref()
                        .is_some_and(|d| d == n.device_id)
                    && let Some(pos) = resp.interact_pointer_pos()
                {
                    let delta = pos - self.map_ed.drag_origin;
                    let nx = self.map_ed.drag_node_start.0 + (delta.x / scale).round() as i32;
                    let ny = self.map_ed.drag_node_start.1 + (delta.y / scale).round() as i32;
                    drag_update = Some((idx, nx, ny));
                }
                if resp.drag_stopped() {
                    self.map_ed.dragging_id = None;
                }

                painter.rect_filled(r.shrink(1.5), egui::CornerRadius::same(6), fill);
                painter.rect_stroke(
                    r.shrink(1.5),
                    egui::CornerRadius::same(6),
                    egui::Stroke::new(if selected { 2.0 } else { 1.0 }, egui::Color32::WHITE),
                    egui::StrokeKind::Inside,
                );
                painter.text(
                    r.center(),
                    egui::Align2::CENTER_CENTER,
                    format!("{}: {}", n.slot, name),
                    egui::FontId::proportional(13.0),
                    egui::Color32::WHITE,
                );
            }

            if let Some((idx, nx, ny)) = drag_update {
                let (w, h) = (self.map_ed.nodes[idx].width, self.map_ed.nodes[idx].height);
                let others: Vec<MapNode> = self
                    .map_ed
                    .nodes
                    .iter()
                    .enumerate()
                    .filter(|&(i, _)| i != idx)
                    .map(|(_, o)| o.clone())
                    .collect();
                let (sx, sy) = snap_position(nx, ny, w, h, &others, SNAP_DIST_PX * 2);
                self.map_ed.nodes[idx].x = sx;
                self.map_ed.nodes[idx].y = sy;
                self.map_ed.dirty = true;
            }

            // Per-selected-computer switches
            let sel_id = self
                .map_ed
                .selected_id
                .clone()
                .unwrap_or_else(|| me_id.clone());
            if let Some(sel) = self
                .map_ed
                .nodes
                .iter_mut()
                .find(|n| n.device_id.eq_ignore_ascii_case(&sel_id))
            {
                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new(format!("Computer #{} switches:", sel.slot)).strong());
                    if ui
                        .checkbox(&mut sel.accept_input, "Accept mouse & keyboard")
                        .changed()
                    {
                        self.map_ed.dirty = true;
                    }
                    if ui
                        .checkbox(&mut sel.accept_windows, "Accept windows")
                        .changed()
                    {
                        self.map_ed.dirty = true;
                    }
                    if ui
                        .checkbox(&mut sel.share_clipboard, "Share clipboard")
                        .changed()
                    {
                        self.map_ed.dirty = true;
                    }
                });
            }

            ui.horizontal(|ui| {
                ui.label("Dead corners");
                if ui
                    .add(
                        egui::DragValue::new(&mut self.map_ed.dead_corners_px)
                            .range(0..=160)
                            .suffix(" px"),
                    )
                    .changed()
                {
                    self.map_ed.dirty = true;
                }
                ui.add_space(12.0);
                ui.label("Crossing push delay");
                if ui
                    .add(
                        egui::DragValue::new(&mut self.map_ed.crossing_delay_ms)
                            .range(0..=400)
                            .suffix(" ms"),
                    )
                    .changed()
                {
                    self.map_ed.dirty = true;
                }
            });

            ui.add_space(4.0);
            ui.horizontal(|ui| {
                let save_ok = can_edit && self.map_ed.dirty && self.busy.is_none();
                if ui
                    .add_enabled(save_ok, theme::primary_button("Save 2D map"))
                    .clicked()
                {
                    let c = ui.ctx().clone();
                    let wire = self.map_ed.wire_nodes();
                    let dc = self.map_ed.dead_corners_px;
                    let cd = self.map_ed.crossing_delay_ms;
                    self.busy = Some("Saving map...");
                    self.bg(&c, move |ctx| {
                        Msg::MapSaved(engine::set_map(ctx, &wire, dc, cd))
                    });
                }
                if ui
                    .add_enabled(
                        can_edit && self.busy.is_none(),
                        theme::secondary_button("Identify screens"),
                    )
                    .clicked()
                {
                    let c = ui.ctx().clone();
                    self.bg(&c, |ctx| {
                        let _ = engine::identify(ctx);
                        Msg::Nothing
                    });
                }
                if ui
                    .add_enabled(
                        can_edit && self.busy.is_none(),
                        theme::secondary_button("Refresh map"),
                    )
                    .clicked()
                {
                    self.map_ed.dirty = false;
                    self.map_ed.loading = true;
                    let c = ui.ctx().clone();
                    self.bg(&c, |ctx| Msg::MapLoaded(engine::get_map(ctx)));
                }
            });
        });
    }

    fn member_row(&mut self, ui: &mut egui::Ui, m: &Member, can_edit: bool) {
        ui.horizontal(|ui| {
            theme::dot(ui, if m.connected { theme::OK } else { theme::IDLE }, 5.0);
            ui.label(RichText::new(&m.name).strong().size(18.0));
            ui.label(theme::muted(m.os_word()));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .add_enabled(
                        can_edit && self.busy.is_none(),
                        theme::secondary_button("Forget"),
                    )
                    .clicked()
                {
                    self.forget_ask = Some(m.device_id.clone());
                }
            });
        });
        ui.label(theme::muted(if m.connected {
            "Connected"
        } else {
            "Not connected right now"
        }));
        ui.horizontal(|ui| {
            ui.label("Where is it?");
            let mut side = m.side;
            let before = side;
            ui.add_enabled_ui(can_edit && self.busy.is_none(), |ui| {
                ui.radio_value(&mut side, Placement::Left, "Left of this one");
                ui.radio_value(&mut side, Placement::Right, "Right of this one");
                ui.radio_value(&mut side, Placement::None, "Not placed");
            });
            if side != before {
                let c = ui.ctx().clone();
                let id = m.device_id.clone();
                self.busy = Some("Saving...");
                self.bg(&c, move |ctx| {
                    Msg::SideChanged(engine::set_side(ctx, &id, side).map(|_| ()))
                });
            }
        });
        if self.forget_ask.as_deref() == Some(m.device_id.as_str()) {
            ui.add_space(2.0);
            egui::Frame::new()
                .fill(theme::BG)
                .corner_radius(egui::CornerRadius::same(10))
                .inner_margin(egui::Margin::same(12))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(format!(
                        "Forget {}? Any windows you sent to it come back. To use it again you pair the two computers again.",
                        m.name
                    ));
                    ui.horizontal(|ui| {
                        if ui
                            .add_enabled(self.busy.is_none(), theme::primary_button("Yes, forget it"))
                            .clicked()
                        {
                            let c = ui.ctx().clone();
                            let id = m.device_id.clone();
                            self.busy = Some("Forgetting...");
                            self.bg(&c, move |ctx| Msg::Forgot(engine::forget(ctx, &id)));
                        }
                        if ui.add(theme::secondary_button("Keep it")).clicked() {
                            self.forget_ask = None;
                        }
                    });
                });
        }
    }

    /// Hotkey, video, sharing, game keys, startup and the Save button.
    fn settings_cards(&mut self, ui: &mut egui::Ui, can_edit: bool) {
        let problems: Problems = config::validate(
            &self
                .form
                .to_config(&self.this_name, self.this_fp.as_deref().unwrap_or(""), true),
            &self.form.port,
        );

        theme::subheading(ui, "Hotkey");
        theme::card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label("Keys used together with the Left or Right arrow to send a window");
            let win_label = if self.linux() { "Meta" } else { "Windows" };
            ui.horizontal(|ui| {
                ui.checkbox(&mut self.form.mods.win, win_label);
                ui.checkbox(&mut self.form.mods.ctrl, "Ctrl");
                ui.checkbox(&mut self.form.mods.alt, "Alt");
                ui.checkbox(&mut self.form.mods.shift, "Shift");
            });
            if let Some(m) = &problems.hotkey {
                ui.label(RichText::new(m).color(theme::BAD));
            }
            self.hotkey_recorder_section(ui, can_edit);
        });

        theme::subheading(ui, "Video");
        theme::card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.checkbox(&mut self.form.video, "Smooth motion video");
            if !self.linux() && self.form.video {
                ui.horizontal(|ui| {
                    ui.label("Codec");
                    ui.radio_value(&mut self.form.codec, Codec::Hevc, "HEVC (best quality)");
                    ui.radio_value(&mut self.form.codec, Codec::H264, "H.264 (most compatible)");
                });
                ui.horizontal(|ui| {
                    ui.label("Maximum");
                    ui.add(
                        egui::DragValue::new(&mut self.form.mbps)
                            .range(8..=1000)
                            .suffix(" Mbit/s"),
                    );
                    ui.label(theme::muted("Lower this on a slow or busy network."));
                });
                if let Some(m) = &problems.mbps {
                    ui.label(RichText::new(m).color(theme::BAD));
                }
            }
        });

        theme::subheading(ui, "Mouse, keyboard and audio");
        theme::card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            self.share_switches(ui);
            if self.form.share_audio {
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.label("Preferred output device:");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.form.audio_out)
                            .hint_text("Auto (System Default)")
                            .desired_width(240.0),
                    );
                });
                ui.horizontal(|ui| {
                    ui.label("Preferred microphone:");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.form.audio_in)
                            .hint_text("Auto (System Default)")
                            .desired_width(240.0),
                    );
                });
            }
        });

        if !self.linux() {
            theme::subheading(ui, "Game keys");
            theme::card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.radio_value(&mut self.form.raw_keys, RawKeys::Auto, "Automatic");
                    ui.radio_value(&mut self.form.raw_keys, RawKeys::On, "Always");
                    ui.radio_value(&mut self.form.raw_keys, RawKeys::Off, "Never");
                });
                ui.label(theme::muted(
                    "Games and full-window apps get real key presses so held keys like W/A/S/D work. Choose Never if an app types double letters.",
                ));
            });
        }

        theme::subheading(ui, "Startup");
        theme::card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.checkbox(&mut self.form.autostart, "Start automatically when this computer starts (needed if this computer has no keyboard of its own)");
        });

        ui.add_space(6.0);
        ui.horizontal(|ui| {
            if ui.add(theme::primary_button("Save")).clicked() {
                self.save();
            }
            if ui
                .add_enabled(
                    can_edit && self.busy.is_none(),
                    theme::secondary_button("Panic: return all & release keys"),
                )
                .clicked()
            {
                let c = ui.ctx().clone();
                self.action(&c, "Running emergency panic...", |ctx| {
                    let r = engine::panic_all(ctx);
                    (r.ok(), r.message("Emergency panic"))
                });
            }
            ui.label(theme::muted(
                "Settings take effect the next time WindowBridge starts.",
            ));
        });
        ui.add_space(12.0);
    }

    fn hotkey_recorder_section(&mut self, ui: &mut egui::Ui, can_edit: bool) {
        if self.map_ed.hotkeys.is_empty() {
            self.map_ed.hotkeys = default_bindings(form_mods_to_proto(self.form.mods));
        }
        let open = self.map_ed.hotkeys_open;
        let linux_names = self.linux();
        let hdr = egui::CollapsingHeader::new("All keyboard shortcuts & key recorder")
            .open(Some(open))
            .show(ui, |ui| {
                // Capture key chord if recording a row.
                if let Some(rec_idx) = self.map_ed.recording_idx {
                    ui.ctx().input(|inp| {
                        for ev in &inp.events {
                            if let egui::Event::Key {
                                key,
                                pressed: true,
                                modifiers,
                                ..
                            } = ev
                            {
                                if *key == egui::Key::Escape && !modifiers.any() {
                                    self.map_ed.recording_idx = None;
                                    return;
                                }
                                if let Some(hid) = egui_key_to_hid(*key) {
                                    let mut mods = wb_proto::Mods::empty();
                                    if modifiers.mac_cmd || modifiers.command && !modifiers.ctrl {
                                        mods |= wb_proto::Mods::META;
                                    }
                                    if modifiers.ctrl {
                                        mods |= wb_proto::Mods::CTRL;
                                    }
                                    if modifiers.alt {
                                        mods |= wb_proto::Mods::ALT;
                                    }
                                    if modifiers.shift {
                                        mods |= wb_proto::Mods::SHIFT;
                                    }
                                    if !mods.is_empty()
                                        && let Some(row) = self.map_ed.hotkeys.get_mut(rec_idx)
                                    {
                                        row.chord = KeyChord { mods, hid };
                                        self.map_ed.hotkeys_dirty = true;
                                        self.map_ed.recording_idx = None;
                                    }
                                }
                            }
                        }
                    });
                }

                let conflicts = detect_conflicts(&self.map_ed.hotkeys);
                if !conflicts.is_empty() {
                    let (_, _, ch) = conflicts[0];
                    ui.label(
                        RichText::new(format!(
                            "Conflict: {} is assigned to more than one action.",
                            ch.format(linux_names)
                        ))
                        .color(theme::BAD),
                    );
                }

                egui::ScrollArea::vertical()
                    .max_height(220.0)
                    .show(ui, |ui| {
                        for (idx, b) in self.map_ed.hotkeys.iter_mut().enumerate() {
                            let is_conflict =
                                conflicts.iter().any(|&(a, c, _)| a == idx || c == idx);
                            ui.horizontal(|ui| {
                                if ui.checkbox(&mut b.enabled, "").changed() {
                                    self.map_ed.hotkeys_dirty = true;
                                }
                                ui.label(b.action.label());
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        let rec = self.map_ed.recording_idx == Some(idx);
                                        let btn_lbl = if rec {
                                            "Press keys... (Esc cancel)".to_string()
                                        } else {
                                            b.chord.format(linux_names)
                                        };
                                        let mut txt = RichText::new(btn_lbl).monospace();
                                        if is_conflict {
                                            txt = txt.color(theme::BAD);
                                        }
                                        if ui.small_button(txt).clicked() {
                                            self.map_ed.recording_idx =
                                                if rec { None } else { Some(idx) };
                                        }
                                    },
                                );
                            });
                        }
                    });

                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    let ok = can_edit
                        && self.map_ed.hotkeys_dirty
                        && conflicts.is_empty()
                        && self.busy.is_none();
                    if ui
                        .add_enabled(ok, theme::secondary_button("Save shortcuts"))
                        .clicked()
                    {
                        let c = ui.ctx().clone();
                        let list = self.map_ed.hotkeys.clone();
                        self.busy = Some("Saving shortcuts...");
                        self.bg(&c, move |ctx| {
                            Msg::HotkeysSaved(engine::set_hotkeys(ctx, &list))
                        });
                    }
                    if ui.small_button("Reset defaults").clicked() {
                        self.map_ed.hotkeys = default_bindings(form_mods_to_proto(self.form.mods));
                        self.map_ed.hotkeys_dirty = true;
                    }
                });
            });
        if hdr.header_response.clicked() {
            self.map_ed.hotkeys_open = !self.map_ed.hotkeys_open;
        }
    }

    /// The mouse/keyboard and copied-text switches (Setup and the wizard share them).
    pub(super) fn share_switches(&mut self, ui: &mut egui::Ui) {
        let share_label = if self.linux() {
            "Let the other computer control this mouse and keyboard"
        } else {
            "Share this mouse and keyboard with the other computer"
        };
        ui.checkbox(&mut self.form.share_input, share_label);
        ui.add_enabled(
            self.form.share_input,
            egui::Checkbox::new(
                &mut self.form.share_clipboard,
                "Share copied text and images between the computers",
            ),
        );
        ui.checkbox(
            &mut self.form.share_audio,
            "Share encrypted LAN audio (speakers & on-demand microphone)",
        );
        let release = format!("{} + End", self.form.mods.words(self.platform));
        ui.label(theme::muted(if self.linux() {
            format!(
                "Turn Barrier/Deskflow off first. Push the pointer through a mapped screen edge, or press {release} to bring it home."
            )
        } else {
            format!(
                "Turn Barrier/Deskflow off first. Push the pointer through the screen edge facing the other computer. To come back, press {release}."
            )
        }));
    }

    pub(super) fn save(&mut self) {
        self.saved_attempt = true;
        if self.dry {
            return;
        }
        let done = self.setup_done();
        let cfg = self
            .form
            .to_config(&self.this_name, self.this_fp.as_deref().unwrap_or(""), done);
        let problems: Problems = config::validate(&cfg, &self.form.port);
        if !problems.is_empty() {
            self.notice = Some(("Please fix the highlighted fields first.".into(), false));
            return;
        }
        if let Err(e) = config::save(&self.ctx.config_dir, &cfg) {
            self.notice = Some((format!("Could not save the settings: {e}"), false));
            return;
        }
        let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("windowbridge-ui"));
        let auto = if cfg.ui.autostart {
            self.autostart.enable(&exe)
        } else {
            self.autostart.disable()
        };
        self.cfg = Some(cfg);
        self.config_error = None;
        let running = self.status().running;
        let mut text = if running {
            "Saved. Stop and Start the engine on Home for the changes to take effect.".to_string()
        } else {
            "Saved.".to_string()
        };
        if let Err(e) = auto {
            text.push_str(&format!(" The startup entry could not be updated: {e}"));
            self.notice = Some((text, false));
        } else {
            self.notice = Some((text, true));
        }
    }
}

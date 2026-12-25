//! The first-run wizard screens ("Add a computer"). The rules are in `wizard.rs`; this file draws
//! each step and runs the engine calls.

use super::*;
use crate::desk::{ErrCtx, Explained, Next, explain};
use crate::engine::JoinTarget;
use crate::wizard::Target;

const LEAD: f32 = 19.0;

fn lead(ui: &mut egui::Ui, text: &str) {
    ui.add(egui::Label::new(RichText::new(text).size(LEAD)).wrap());
}

fn hint(ui: &mut egui::Ui, text: &str) {
    ui.add(egui::Label::new(RichText::new(text).size(16.0).color(theme::MUTED)).wrap());
}

fn big_button(text: &str, primary: bool, width: f32) -> egui::Button<'static> {
    let b = if primary {
        egui::Button::new(
            RichText::new(text)
                .size(19.0)
                .strong()
                .color(Color32::WHITE),
        )
        .fill(theme::ACCENT_DARK)
    } else {
        egui::Button::new(RichText::new(text).size(19.0))
    };
    b.corner_radius(egui::CornerRadius::same(12))
        .min_size(Vec2::new(width, 54.0))
}

fn chip(ui: &mut egui::Ui, text: &str, colour: Color32) {
    egui::Frame::new()
        .fill(theme::CARD_HOVER)
        .corner_radius(egui::CornerRadius::same(7))
        .inner_margin(egui::Margin::symmetric(9, 3))
        .show(ui, |ui| {
            ui.label(RichText::new(text).size(14.0).color(colour));
        });
}

fn countdown(secs: u32) -> String {
    format!("{}:{:02}", secs / 60, secs % 60)
}

/// `482913` as `482 913`.
fn spaced_pin(pin: &str) -> String {
    if pin.len() == 6 {
        format!("{} {}", &pin[..3], &pin[3..])
    } else {
        pin.to_string()
    }
}

/// Two monitors side by side; the one that is "this computer" is outlined.
fn desk_picture(ui: &mut egui::Ui, this_name: &str, other_name: &str, side: Option<Placement>) {
    let width = ui.available_width().min(600.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 150.0), egui::Sense::hover());
    let gap = 40.0;
    let bw = (width - gap) / 2.0;
    let mon = |x: f32| {
        egui::Rect::from_min_size(
            egui::pos2(rect.left() + x, rect.top()),
            Vec2::new(bw, 110.0),
        )
    };
    let (left, right) = (mon(0.0), mon(bw + gap));
    let (left_is_this, other_known) = match side {
        Some(Placement::Left) => (false, true),
        Some(Placement::Right) => (true, true),
        _ => (true, false),
    };
    let p = ui.painter();
    for (r, is_this) in [(left, left_is_this), (right, !left_is_this)] {
        let (fill, label, stroke) = if is_this {
            (
                theme::CARD_HOVER,
                format!("This computer\n({})", short(this_name, 18)),
                egui::Stroke::new(3.0, theme::ACCENT),
            )
        } else if other_known {
            (
                theme::ACCENT_DARK,
                short(other_name, 20),
                egui::Stroke::new(1.0, theme::ACCENT),
            )
        } else {
            (
                theme::CARD,
                "?".to_string(),
                egui::Stroke::new(1.0, theme::IDLE),
            )
        };
        p.rect_filled(r, egui::CornerRadius::same(10), fill);
        p.rect_stroke(
            r,
            egui::CornerRadius::same(10),
            stroke,
            egui::StrokeKind::Inside,
        );
        p.text(
            r.center(),
            egui::Align2::CENTER_CENTER,
            label,
            egui::FontId::new(18.0, egui::FontFamily::Proportional),
            theme::TEXT,
        );
        // stand
        let sx = r.center().x;
        p.rect_filled(
            egui::Rect::from_center_size(egui::pos2(sx, r.bottom() + 10.0), Vec2::new(14.0, 20.0)),
            egui::CornerRadius::same(2),
            theme::IDLE,
        );
        p.rect_filled(
            egui::Rect::from_center_size(egui::pos2(sx, r.bottom() + 21.0), Vec2::new(70.0, 6.0)),
            egui::CornerRadius::same(3),
            theme::IDLE,
        );
    }
}

impl App {
    /// A wizard that picks up where it was left (paired, but "Where is it?" never finished).
    pub(super) fn resume_where(&self, w: &mut Wizard) {
        let members = self.members();
        if let Some(m) = members.last() {
            w.target = Some(Target {
                device_id: Some(m.device_id.clone()),
                name: m.name.clone(),
                os: m.os.clone(),
                addr: None,
                already_paired: true,
            });
            w.paired = Some(m.clone());
            w.phase = Phase::Paired;
            if m.side != Placement::None {
                w.side = Some(m.side);
            }
        }
    }

    /// Timers and polling while the wizard is open.
    pub(super) fn drive_wizard(&mut self, ctx: &egui::Context) {
        if self.dry || !self.wiz_open {
            return;
        }
        let Some(w) = self.wiz.as_mut() else { return };
        if self.last_tick.elapsed() > Duration::from_secs(5) {
            self.last_tick = Instant::now();
        }
        while self.last_tick.elapsed() >= Duration::from_secs(1) {
            self.last_tick += Duration::from_secs(1);
            w.tick();
        }
        let step = w.step;
        let showing = matches!(w.phase, Phase::Showing { .. });
        if step == Step::Find
            && !self.discover_inflight
            && self.last_discover.elapsed() >= Duration::from_secs(1)
        {
            self.discover_inflight = true;
            self.bg(ctx, |c| Msg::Discovery(discover_starting_engine(c)));
        }
        if step == Step::Pair
            && showing
            && !self.status_inflight
            && self.last_pair_poll.elapsed() >= Duration::from_secs(1)
        {
            self.status_inflight = true;
            self.bg(ctx, |c| Msg::PairStatus(engine::pair_status(c)));
        }
        ctx.request_repaint_after(Duration::from_millis(500));
    }

    pub(super) fn page_wizard(&mut self, ui: &mut egui::Ui) {
        let Some(mut w) = self.wiz.take() else { return };
        // ---- header
        ui.spacing_mut().item_spacing.y = 8.0;
        ui.horizontal(|ui| {
            for s in Step::ALL {
                let colour = if s == w.step {
                    theme::ACCENT
                } else if s.number() < w.step.number() {
                    theme::OK
                } else {
                    theme::IDLE
                };
                theme::dot(ui, colour, 4.0);
            }
            ui.label(theme::muted(format!(
                "Step {} of {}",
                w.step.number(),
                Step::ALL.len()
            )));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if w.step != Step::Done && ui.small_button("Finish later").clicked() {
                    self.wiz_open = false;
                }
            });
        });
        ui.label(RichText::new(w.step.title()).size(30.0).strong());

        match w.step {
            Step::Name => self.wiz_name(ui, &mut w),
            Step::Find => self.wiz_find(ui, &mut w),
            Step::Pair => self.wiz_pair(ui, &mut w),
            Step::Where => self.wiz_where(ui, &mut w),
            Step::Share => self.wiz_share(ui),
            Step::Done => self.wiz_done(ui, &mut w),
        }

        if let Some(m) = self.wiz_msg.clone() {
            ui.label(RichText::new(m).size(16.0).color(theme::BAD));
        }
        self.wiz = Some(w);
        ui.add_space(12.0);
    }

    /// Back / Next, pinned to the bottom of the window.
    pub(super) fn wizard_footer(&mut self, ui: &mut egui::Ui) {
        let Some(mut w) = self.wiz.take() else { return };
        let mut finished = false;
        let busy = self.wiz_busy;
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            let can_back = w.step != Step::Name && busy.is_none();
            if ui
                .add_enabled(can_back, big_button("Back", false, 120.0))
                .clicked()
            {
                if w.needs_cancel() {
                    let c = ui.ctx().clone();
                    self.bg(&c, |ctx| {
                        let _ = engine::pair_cancel(ctx);
                        Msg::Nothing
                    });
                }
                w.back();
                self.wiz_msg = None;
            }
            let label = if w.step == Step::Done {
                "Finish"
            } else {
                "Next"
            };
            let enabled = busy.is_none() && (w.can_next() || w.step == Step::Done);
            if ui
                .add_enabled(enabled, big_button(label, true, 160.0))
                .clicked()
            {
                let c = ui.ctx().clone();
                match w.step {
                    Step::Name => {
                        let name = w.name.trim().to_string();
                        self.wiz_busy = Some("Saving the name...");
                        self.bg(&c, move |ctx| {
                            Msg::NameSaved(
                                engine::ensure_running(ctx)
                                    .and_then(|()| engine::rename(ctx, &name)),
                            )
                        });
                    }
                    Step::Where => {
                        let id = w
                            .paired
                            .as_ref()
                            .map(|m| m.device_id.clone())
                            .unwrap_or_default();
                        let side = w.side.unwrap_or(Placement::None);
                        if id.is_empty() {
                            w.next();
                        } else {
                            self.wiz_busy = Some("Saving...");
                            self.bg(&c, move |ctx| {
                                Msg::SideSaved(engine::set_side(ctx, &id, side).map(|_| ()))
                            });
                        }
                    }
                    Step::Share => self.wiz_save_share(&c),
                    Step::Done => {
                        finished = true;
                    }
                    _ => {
                        w.next();
                        self.wiz_msg = None;
                    }
                }
            }
            if busy.is_some() {
                ui.spinner();
                ui.label(theme::muted(busy.unwrap_or_default()));
            }
        });

        if finished {
            self.finish_wizard();
        } else {
            self.wiz = Some(w);
        }
        ui.add_space(4.0);
    }

    fn finish_wizard(&mut self) {
        self.wiz = None;
        self.wiz_open = false;
        self.page = Page::Home;
        if self.dry {
            return;
        }
        let cfg = self
            .form
            .to_config(&self.this_name, self.this_fp.as_deref().unwrap_or(""), true);
        match config::save(&self.ctx.config_dir, &cfg) {
            Ok(()) => {
                self.cfg = Some(cfg);
                self.notice = Some(("WindowBridge is ready.".into(), true));
            }
            Err(e) => self.notice = Some((format!("Could not save the settings: {e}"), false)),
        }
    }

    // ------------------------------------------------------------ steps

    fn wiz_name(&mut self, ui: &mut egui::Ui, w: &mut Wizard) {
        lead(
            ui,
            "What should this computer be called? The other computer shows this name, so pick something you will recognise.",
        );
        ui.add(
            egui::TextEdit::singleline(&mut w.name)
                .font(egui::FontId::new(24.0, egui::FontFamily::Proportional))
                .desired_width(380.0)
                .char_limit(63),
        );
        hint(
            ui,
            "You can keep the name that is already there. You can change it later in Setup.",
        );
    }

    fn wiz_find(&mut self, ui: &mut egui::Ui, w: &mut Wizard) {
        lead(
            ui,
            "On the other computer, open WindowBridge too. Computers on your network appear below by themselves.",
        );
        let devices = self
            .found
            .as_ref()
            .map(|d| d.devices.clone())
            .unwrap_or_default();
        let selected = w.target.as_ref().and_then(|t| t.device_id.clone());
        if devices.is_empty() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(theme::muted("Looking for computers..."));
            });
        }
        for d in &devices {
            let is_sel = selected.as_deref() == Some(d.device_id.as_str());
            egui::Frame::new()
                .fill(if is_sel {
                    theme::CARD_HOVER
                } else {
                    theme::CARD
                })
                .stroke(if is_sel {
                    egui::Stroke::new(2.0, theme::ACCENT)
                } else {
                    egui::Stroke::NONE
                })
                .corner_radius(egui::CornerRadius::same(14))
                .inner_margin(egui::Margin::same(16))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(&d.name).size(22.0).strong());
                        chip(ui, desk::os_word(&d.os), theme::MUTED);
                        if d.paired {
                            chip(ui, "Already paired", theme::OK);
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if is_sel {
                                ui.label(RichText::new("Chosen").size(LEAD).color(theme::OK));
                            } else if ui.add(big_button("Choose", true, 130.0)).clicked() {
                                w.choose_found(&d.device_id, &d.name, &d.os, d.paired);
                            }
                        });
                    });
                });
        }
        if let Some(t) = &w.target
            && t.device_id.is_none()
        {
            ui.label(
                RichText::new(format!("Chosen: {}", t.label()))
                    .size(LEAD)
                    .color(theme::OK),
            );
        }
        if let Some(msg) = w.unsupported_pair() {
            ui.add(egui::Label::new(RichText::new(msg).size(LEAD).color(theme::WARN)).wrap());
        }
        let empty = w.empty_hint(devices.len());
        if empty {
            theme::card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(RichText::new("No other computer found yet").size(20.0).strong());
                lead(ui, "Please check that:");
                lead(ui, "1. Both computers are switched on.");
                lead(
                    ui,
                    "2. Both are on the same network (the same Wi-Fi or the same router).",
                );
                lead(ui, "3. WindowBridge is open on the other computer.");
                hint(
                    ui,
                    "Still nothing after a minute? Some networks do not let computers see each other. Type its address below instead.",
                );
            });
        }
        ui.add_space(4.0);
        ui.label(RichText::new("Or enter its address").size(18.0).strong());
        hint(
            ui,
            "On the other computer, open Setup. The address is a number like 192.168.1.20.",
        );
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut w.addr_input)
                    .hint_text("for example 192.168.1.20")
                    .font(egui::FontId::new(20.0, egui::FontFamily::Proportional))
                    .desired_width(280.0),
            );
            if ui
                .add_enabled(
                    !w.addr_input.trim().is_empty(),
                    theme::primary_button("Use this address"),
                )
                .clicked()
            {
                w.use_address();
            }
        });
        let _ = &self.platform;
    }

    fn wiz_pair(&mut self, ui: &mut egui::Ui, w: &mut Wizard) {
        let other = w
            .target
            .as_ref()
            .map(Target::label)
            .unwrap_or_else(|| "the other computer".into());
        let c = ui.ctx().clone();
        match w.phase.clone() {
            Phase::Choose => {
                lead(
                    ui,
                    &format!(
                        "To make sure only you can connect, pair the two computers with a 6 digit PIN. Pick one of the two ways, then do the other one on {other}."
                    ),
                );
                let mut show = false;
                let mut typ = false;
                ui.columns(2, |cols| {
                    for (i, col) in cols.iter_mut().enumerate() {
                        theme::card().show(col, |ui| {
                            ui.set_width(ui.available_width());
                            ui.set_min_height(150.0);
                            if i == 0 {
                                ui.label(RichText::new("Show a PIN on this computer").size(21.0).strong());
                                hint(ui, &format!("A number appears here. You then type it on {other}."));
                                ui.add_space(4.0);
                                show = ui
                                    .add(big_button("Show a PIN", true, ui.available_width()))
                                    .clicked();
                            } else {
                                ui.label(RichText::new("Type the PIN shown on the other computer").size(21.0).strong());
                                hint(ui, &format!("On {other}, choose \"Show a PIN\" first. Then type the number here."));
                                ui.add_space(4.0);
                                typ = ui
                                    .add(big_button("Type a PIN", false, ui.available_width()))
                                    .clicked();
                            }
                        });
                    }
                });
                if show {
                    w.choose_show();
                    self.bg(&c, |ctx| Msg::PinShown(engine::pair_show(ctx)));
                }
                if typ {
                    w.choose_type();
                }
            }
            Phase::Starting => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    lead(ui, "Getting a PIN...");
                });
            }
            Phase::Showing {
                pin,
                seconds_left,
                attempts_left,
            } => {
                lead(
                    ui,
                    &format!(
                        "On {other}, choose \"Type the PIN shown on the other computer\" and type this number:"
                    ),
                );
                theme::card().show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.vertical_centered(|ui| {
                        ui.label(
                            RichText::new(spaced_pin(&pin))
                                .monospace()
                                .size(72.0)
                                .strong()
                                .color(theme::TEXT),
                        );
                        ui.label(theme::muted(format!(
                            "Valid for {}   |   {} {} left",
                            countdown(seconds_left),
                            attempts_left,
                            if attempts_left == 1 { "try" } else { "tries" }
                        )));
                    });
                });
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(theme::muted("Waiting for the other computer..."));
                });
                if ui.add(theme::secondary_button("Cancel")).clicked() {
                    w.reset_pair();
                    self.bg(&c, |ctx| {
                        let _ = engine::pair_cancel(ctx);
                        Msg::Nothing
                    });
                }
            }
            Phase::Typing => {
                lead(
                    ui,
                    &format!(
                        "Type the 6 digit PIN that {other} is showing. If it shows no PIN, press \"Show a PIN\" there first."
                    ),
                );
                let mut text = w.pin_input.clone();
                ui.add(
                    egui::TextEdit::singleline(&mut text)
                        .hint_text("000000")
                        .font(egui::FontId::new(44.0, egui::FontFamily::Monospace))
                        .desired_width(250.0)
                        .char_limit(12),
                );
                if text != w.pin_input {
                    w.set_pin_input(&text);
                }
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(w.pin_ready(), big_button("Pair", true, 160.0))
                        .clicked()
                        && let Some(target) = join_target(w)
                    {
                        let pin = w.pin_input.clone();
                        let side = w.side.unwrap_or(Placement::None);
                        if w.join_started() {
                            self.bg(&c, move |ctx| {
                                Msg::Joined(engine::pair_join(ctx, &target, &pin, side))
                            });
                        }
                    }
                    if ui
                        .add(big_button("Choose another way", false, 200.0))
                        .clicked()
                    {
                        w.reset_pair();
                    }
                });
            }
            Phase::Joining => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    lead(ui, &format!("Pairing with {other}..."));
                });
            }
            Phase::Failed(e) => self.wiz_failed(ui, w, &e),
            Phase::Locked { seconds_left } => {
                ui.label(
                    RichText::new(format!(
                        "Pairing is locked after too many wrong tries. You can try again in {} seconds.",
                        seconds_left
                    ))
                    .size(LEAD)
                    .color(theme::WARN),
                );
                hint(
                    ui,
                    "This is a safety feature: it stops anyone from guessing the PIN.",
                );
            }
            Phase::Paired => {
                let name = w
                    .paired
                    .as_ref()
                    .map(|m| m.name.clone())
                    .filter(|n| !n.is_empty())
                    .unwrap_or(other);
                ui.horizontal(|ui| {
                    theme::dot(ui, theme::OK, 8.0);
                    ui.label(
                        RichText::new(format!("Paired with {name}"))
                            .size(26.0)
                            .strong()
                            .color(theme::OK),
                    );
                });
                lead(
                    ui,
                    "The two computers now trust each other. Press Next to say where it sits.",
                );
            }
        }
    }

    fn wiz_failed(&mut self, ui: &mut egui::Ui, w: &mut Wizard, e: &Explained) {
        let c = ui.ctx().clone();
        ui.add(egui::Label::new(RichText::new(&e.text).size(LEAD).color(theme::BAD)).wrap());
        ui.horizontal_wrapped(|ui| match e.next {
            Next::Retry => {
                if ui.add(big_button("Try again", true, 160.0)).clicked() {
                    // Back to wherever the person was: typing keeps the typing screen.
                    w.choose_type();
                }
                if ui
                    .add(big_button("Show a PIN here instead", false, 260.0))
                    .clicked()
                {
                    w.choose_show();
                    self.bg(&c, |ctx| Msg::PinShown(engine::pair_show(ctx)));
                }
            }
            Next::ShowPin => {
                if ui.add(big_button("Show a new PIN", true, 200.0)).clicked() {
                    w.choose_show();
                    self.bg(&c, |ctx| Msg::PinShown(engine::pair_show(ctx)));
                }
                if ui
                    .add(big_button("Type a PIN instead", false, 220.0))
                    .clicked()
                {
                    w.choose_type();
                }
            }
            Next::Checker => {
                if ui.add(big_button("Check my setup", true, 200.0)).clicked() {
                    self.wiz_open = false;
                    self.page = Page::Check;
                }
                if ui.add(big_button("Try again", false, 160.0)).clicked() {
                    w.reset_pair();
                }
            }
            Next::Address => {
                if ui
                    .add(big_button("Go back and look again", true, 280.0))
                    .clicked()
                {
                    w.target = None;
                    w.find_secs = 0;
                    w.step = Step::Find;
                }
            }
            Next::Start => {
                if ui
                    .add(big_button("Start WindowBridge", true, 240.0))
                    .clicked()
                {
                    self.bg(&c, |ctx| {
                        let r = engine::ensure_running(ctx);
                        Msg::Done {
                            ok: r.is_ok(),
                            text: match r {
                                Ok(()) => "WindowBridge is running.".into(),
                                Err(f) => explain(&f.code, &ErrCtx::default()).text,
                            },
                        }
                    });
                    w.reset_pair();
                }
            }
            Next::Wait | Next::Done => {
                if ui.add(big_button("OK", true, 120.0)).clicked() {
                    w.reset_pair();
                }
            }
        });
    }

    fn wiz_where(&mut self, ui: &mut egui::Ui, w: &mut Wizard) {
        let other = w
            .paired
            .as_ref()
            .map(|m| m.name.clone())
            .filter(|n| !n.is_empty())
            .or_else(|| w.target.as_ref().map(Target::label))
            .unwrap_or_else(|| "the other computer".into());
        let me = self.me_name();
        lead(
            ui,
            &format!(
                "Sit in front of this computer. Where is {other}? This tells WindowBridge which screen edge leads to it, and which arrow key sends a window there."
            ),
        );
        desk_picture(ui, &me, &other, w.side);
        ui.add_space(24.0);
        ui.horizontal(|ui| {
            for (side, text) in [
                (Placement::Left, "To the LEFT of this computer"),
                (Placement::Right, "To the RIGHT of this computer"),
            ] {
                let on = w.side == Some(side);
                let b = egui::Button::new(RichText::new(text).size(19.0).strong().color(if on {
                    Color32::WHITE
                } else {
                    theme::TEXT
                }))
                .fill(if on { theme::ACCENT_DARK } else { theme::CARD })
                .corner_radius(egui::CornerRadius::same(12))
                .min_size(Vec2::new(280.0, 56.0));
                if ui.add(b).clicked() {
                    w.choose_side(side);
                }
            }
        });
        hint(ui, "You can change this any time in Setup.");
    }

    fn wiz_share(&mut self, ui: &mut egui::Ui) {
        lead(
            ui,
            "Choose what the two computers share. You can change all of this later in Setup.",
        );
        theme::card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            let (mk_label, mk_hint) = if self.linux() {
                (
                    "Mouse and keyboard",
                    "Let the other computer use this mouse and keyboard. This computer asks you for permission once.",
                )
            } else {
                (
                    "Mouse and keyboard",
                    "Move the mouse across the screen edge to control the other computer too.",
                )
            };
            ui.checkbox(
                &mut self.form.share_input,
                RichText::new(mk_label).size(LEAD).strong(),
            );
            hint(ui, mk_hint);
            ui.add_space(4.0);
            ui.add_enabled(
                self.form.share_input,
                egui::Checkbox::new(
                    &mut self.form.share_clipboard,
                    RichText::new("Copied text").size(LEAD).strong(),
                ),
            );
            hint(ui, "Copy on one computer, paste on the other. Text and images are shared. Needs mouse and keyboard sharing.");
            ui.add_space(4.0);
            ui.checkbox(
                &mut self.form.share_audio,
                RichText::new("Encrypted LAN audio").size(LEAD).strong(),
            );
            hint(ui, "Stream desktop audio and on-demand microphone over the same encrypted QUIC link (0 B/s when silent).");
            ui.add_space(4.0);
            ui.checkbox(
                &mut self.form.autostart,
                RichText::new(
                    "Start automatically when this computer starts (needed if this computer has no keyboard of its own)",
                )
                .size(LEAD)
                .strong(),
            );
            hint(ui, "WindowBridge opens by itself when you sign in to this computer.");
        });
        if self.form.share_input {
            hint(
                ui,
                "If Barrier, Deskflow or Input Leap is installed, switch it off first so the two do not fight.",
            );
        }
    }

    /// Share step "Next": save the settings, restart the engine if the sharing choice changed.
    fn wiz_save_share(&mut self, c: &egui::Context) {
        if self.dry {
            return;
        }
        let cfg = self.form.to_config(
            &self.this_name,
            self.this_fp.as_deref().unwrap_or(""),
            false,
        );
        if let Err(e) = config::save(&self.ctx.config_dir, &cfg) {
            self.wiz_msg = Some(format!("Could not save the settings: {e}"));
            return;
        }
        let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("windowbridge-ui"));
        let auto = if cfg.ui.autostart {
            self.autostart.enable(&exe)
        } else {
            self.autostart.disable()
        };
        if let Err(e) = auto {
            self.wiz_msg = Some(format!("The startup entry could not be changed: {e}"));
            return;
        }
        let changed = self.share_before
            != (
                cfg.ui.share_input,
                cfg.ui.share_clipboard,
                cfg.ui.share_audio,
            );
        self.share_before = (
            cfg.ui.share_input,
            cfg.ui.share_clipboard,
            cfg.ui.share_audio,
        );
        self.cfg = Some(cfg);
        let running = self.status().running;
        self.wiz_busy = Some(if changed && running {
            "Applying..."
        } else {
            "Saving..."
        });
        self.bg(c, move |ctx| {
            if changed && running {
                let s = engine::stop_engine(ctx, Duration::from_secs(20));
                if s["ok"] != true {
                    return Msg::ShareSaved(Err(
                        "WindowBridge could not restart. Press Stop and Start on Home.".into(),
                    ));
                }
                let v = engine::start_engine(ctx, Duration::from_secs(25));
                if v["ok"] != true {
                    return Msg::ShareSaved(Err(
                        "WindowBridge could not start again. Press Start on Home.".into(),
                    ));
                }
            }
            Msg::ShareSaved(Ok(()))
        });
    }

    fn wiz_done(&mut self, ui: &mut egui::Ui, w: &mut Wizard) {
        let other = w
            .paired
            .as_ref()
            .map(|m| m.name.clone())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| "the other computer".into());
        ui.horizontal(|ui| {
            theme::dot(ui, theme::OK, 8.0);
            ui.label(
                RichText::new(format!("This computer and {other} are connected."))
                    .size(24.0)
                    .strong()
                    .color(theme::OK),
            );
        });
        let mods = self.form.mods.words(self.platform);
        let (toward, away) = match w.side {
            Some(Placement::Right) => ("Right", "Left"),
            _ => ("Left", "Right"),
        };
        theme::card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new("Your hotkeys").size(20.0).strong());
            let (send, back) = if self.linux() {
                (
                    format!("Send the window back to {other}"),
                    format!("Bring the active window here from {other}"),
                )
            } else {
                (
                    format!("Send the active window to {other}"),
                    format!("Bring the newest window back from {other}"),
                )
            };
            for (keys, what) in [
                (format!("{mods} + {toward} arrow"), send),
                (format!("{mods} + {away} arrow"), back),
            ] {
                ui.label(RichText::new(keys).size(LEAD).strong().color(theme::ACCENT));
                ui.label(RichText::new(what).size(16.0));
            }
        });
        theme::card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new("Try it").size(20.0).strong());
            let t = if self.linux() {
                format!("On {other}, click a window and press the hotkey with the arrow that points at this computer. It appears here.")
            } else {
                format!("Click any window, then press {mods} + {toward} arrow. It appears on {other}. Press {mods} + {away} arrow to bring it back.")
            };
            lead(ui, &t);
            if self.form.share_input && !self.linux() {
                lead(
                    ui,
                    &format!("To use the mouse across both screens, push the pointer through the {} edge of the screen.", toward.to_lowercase()),
                );
            }
        });
        hint(
            ui,
            "If something does not work, open \"Check my setup\" from the menu on the left.",
        );
    }

    // ------------------------------------------------------------ screenshots

    /// Every wizard screen with representative data, for `--screenshot`.
    pub(super) fn wizard_shots(&self) -> Vec<(String, Shot)> {
        let me = "PC-Tim";
        let target = |name: &str, os: &str| Target {
            device_id: Some("c1f37a90be24d815".into()),
            name: name.into(),
            os: os.into(),
            addr: None,
            already_paired: false,
        };
        let at = |step: Step| {
            let mut w = Wizard::at(me, step);
            w.local = Platform::Windows;
            w
        };
        let paired = Member {
            device_id: "c1f37a90be24d815".into(),
            name: "Living-room-PC".into(),
            os: "linux".into(),
            ..Member::default()
        };
        let mk = |stem: &str, w: Wizard| (stem.to_string(), Shot::Wizard(Box::new(w)));
        let mut find = at(Step::Find);
        find.find_secs = 2;
        find.choose_found("c1f37a90be24d815", "Living-room-PC", "linux", false);
        let mut win_win = at(Step::Find);
        win_win.choose_found("c1f37a90be24d815", "Living-room-PC", "windows", false);
        let mut linux_linux = at(Step::Find);
        linux_linux.local = Platform::Linux;
        linux_linux.choose_found("c1f37a90be24d815", "linux-ai", "linux", false);
        let mut find_empty = at(Step::Find);
        find_empty.find_secs = 7;
        let pair = |phase: Phase| {
            let mut w = at(Step::Pair);
            w.target = Some(target("Living-room-PC", "linux"));
            w.phase = phase;
            w
        };
        let choose = pair(Phase::Choose);
        let show = pair(Phase::Showing {
            pin: "482913".into(),
            seconds_left: 97,
            attempts_left: 3,
        });
        let mut typing = pair(Phase::Typing);
        typing.pin_input = "482".into();
        let ec = |t| ErrCtx {
            tries_left: t,
            wait_s: None,
            other: Some("Living-room-PC".into()),
        };
        let wrong = pair(Phase::Failed(explain("wrong_pin", &ec(Some(2)))));
        let unreachable = pair(Phase::Failed(explain("unreachable", &ec(None))));
        let locked = pair(Phase::Locked { seconds_left: 41 });
        let mut done_pair = pair(Phase::Paired);
        done_pair.paired = Some(paired.clone());
        let mut wh = at(Step::Where);
        wh.paired = Some(paired.clone());
        wh.target = Some(target("Living-room-PC", "linux"));
        wh.side = Some(Placement::Left);
        let share = at(Step::Share);
        let mut done = at(Step::Done);
        done.paired = Some(paired);
        done.side = Some(Placement::Left);
        vec![
            mk("wizard-1-name", at(Step::Name)),
            mk("wizard-2-find", find),
            mk("wizard-2-find-empty", find_empty),
            mk("wizard-2-find-windows-windows", win_win),
            mk("wizard-2-find-linux-linux", linux_linux),
            mk("wizard-3-pair-choose", choose),
            mk("wizard-3-pair-show", show),
            mk("wizard-3-pair-type", typing),
            mk("wizard-3-pair-wrong-pin", wrong),
            mk("wizard-3-pair-unreachable", unreachable),
            mk("wizard-3-pair-locked", locked),
            mk("wizard-3-pair-paired", done_pair),
            mk("wizard-4-where", wh),
            mk("wizard-5-share", share),
            mk("wizard-6-done", done),
        ]
    }
}

/// Who `pair-join` talks to: the computer picked from the list, else the typed address.
fn join_target(w: &Wizard) -> Option<JoinTarget> {
    let t = w.target.as_ref()?;
    match (&t.device_id, &t.addr) {
        (Some(id), _) => Some(JoinTarget::Device(id.clone())),
        (None, Some(a)) => Some(JoinTarget::Addr(a.clone())),
        _ => None,
    }
}

/// `discover`, starting the engine first when it is not running yet.
fn discover_starting_engine(c: &Ctx) -> Result<Discovery, Fail> {
    match engine::discover(c) {
        Err(f) if f.code == "no_agent" || f.code == "no_reply" => {
            engine::ensure_running(c)?;
            engine::discover(c)
        }
        r => r,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pin_and_countdown_text() {
        assert_eq!(spaced_pin("482913"), "482 913");
        assert_eq!(countdown(97), "1:37");
        assert_eq!(countdown(5), "0:05");
    }

    #[test]
    fn join_target_prefers_the_listed_computer() {
        let mut w = Wizard::at("x", Step::Pair);
        assert!(join_target(&w).is_none());
        w.addr_input = "10.0.0.2".into();
        assert!(w.use_address());
        assert_eq!(join_target(&w), Some(JoinTarget::Addr("10.0.0.2".into())));
        w.choose_found("abcd", "n", "linux", false);
        assert_eq!(join_target(&w), Some(JoinTarget::Device("abcd".into())));
    }
}

//! The "Check my setup" page: findings from `checker.rs` with their "Fix it" buttons.

use super::*;
use crate::checker::{Fix, Level};

impl App {
    pub(super) fn page_check(&mut self, ui: &mut egui::Ui) {
        theme::heading(ui, "Check my setup");
        ui.label(theme::muted(
            "A quick look at the usual causes of trouble. Green is fine. Amber is worth a look. Red needs fixing.",
        ));
        if !self.checks_asked && !self.dry {
            self.checks_asked = true;
            let c = ui.ctx().clone();
            self.run_checks(&c);
        }
        ui.horizontal(|ui| {
            if ui
                .add_enabled(!self.checks_running, theme::primary_button("Check again"))
                .clicked()
            {
                let c = ui.ctx().clone();
                self.run_checks(&c);
            }
            if self.checks_running {
                ui.spinner();
            }
        });
        let findings = self.checks.clone().unwrap_or_default();
        if !findings.is_empty() {
            let (colour, text) = match checker::worst(&findings) {
                Level::Ok => (theme::OK, "Everything looks fine."),
                Level::Warn => (theme::WARN, "A few things are worth a look."),
                Level::Bad => (theme::BAD, "Something needs fixing."),
            };
            ui.horizontal(|ui| {
                theme::dot(ui, colour, 7.0);
                ui.label(RichText::new(text).size(20.0).strong());
            });
        }
        let mut fix: Option<Fix> = None;
        for f in &findings {
            theme::card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal_top(|ui| {
                    let colour = match f.level {
                        Level::Ok => theme::OK,
                        Level::Warn => theme::WARN,
                        Level::Bad => theme::BAD,
                    };
                    theme::dot(ui, colour, 7.0);
                    ui.vertical(|ui| {
                        ui.label(RichText::new(&f.title).strong().size(18.0));
                        ui.add(egui::Label::new(&f.text).wrap());
                        if let Some(x) = &f.fix {
                            ui.add_space(2.0);
                            if let Fix::CopyCommand(cmd) = x {
                                ui.label(RichText::new(cmd).monospace().size(13.0));
                            }
                            if ui
                                .add_enabled(self.busy.is_none(), theme::primary_button(x.label()))
                                .clicked()
                            {
                                fix = Some(x.clone());
                            }
                        }
                    });
                });
            });
        }
        if let Some(x) = fix {
            let c = ui.ctx().clone();
            self.apply_fix(&c, x);
        }
        ui.add_space(12.0);
    }

    /// Gather the facts off the UI thread and judge them.
    pub(super) fn run_checks(&mut self, egui_ctx: &egui::Context) {
        if self.dry {
            return;
        }
        self.checks_running = true;
        let st = self.status();
        let members = self.members();
        let (share_input, share_clipboard, share_audio) = self
            .cfg
            .as_ref()
            .map(|c| (c.ui.share_input, c.ui.share_clipboard, c.ui.share_audio))
            .unwrap_or((false, true, true));
        self.bg(egui_ctx, move |ctx| {
            let disc = if st.running {
                engine::discover(ctx).ok()
            } else {
                None
            };
            let facts = checker::gather(
                ctx,
                &st,
                &members,
                disc.as_ref(),
                share_input,
                share_clipboard,
                share_audio,
            );
            Msg::Checks(checker::evaluate(&facts))
        });
    }

    fn apply_fix(&mut self, egui_ctx: &egui::Context, fix: Fix) {
        match fix {
            Fix::StartEngine => self.start(egui_ctx),
            Fix::AddFirewall => {
                let params = checker::firewall_add_params(&self.ctx.engine);
                self.action(egui_ctx, "Waiting for your permission...", move |_| {
                    match sys::run_netsh_elevated(&params) {
                        Ok(()) => (
                            true,
                            "Done. Other computers on your private network can now connect.".into(),
                        ),
                        Err(e) => (false, e),
                    }
                });
            }
            Fix::CopyCommand(cmd) => {
                egui_ctx.copy_text(cmd);
                self.notice = Some((
                    "Command copied. Open a terminal, paste it with Ctrl+Shift+V and press Enter, then press Check again."
                        .into(),
                    true,
                ));
            }
            Fix::AddComputer => self.open_wizard(Step::Find),
        }
    }
}

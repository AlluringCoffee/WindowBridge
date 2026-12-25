//! The first-run wizard as a pure state machine (no I/O, no egui): which screen is showing, what
//! the person has chosen, and how engine answers move it along. `app.rs` draws it and runs the
//! engine calls; every rule worth testing is here.

use crate::config::Platform;
use crate::desk::{
    ErrCtx, Explained, Fail, Member, Next, PairState, PairStatus, PinShown, Placement, explain,
};

/// Wrong tries the other computer allows before it locks pairing (P1.md section 4).
pub const MAX_TRIES: u32 = 3;
/// How long the other computer stays locked.
pub const LOCK_SECONDS: u32 = 60;
/// Seconds without finding anything before the "check these things" text appears.
pub const EMPTY_AFTER_S: u32 = 5;
pub const PIN_LEN: usize = 6;
pub const WINDOWS_TO_WINDOWS: &str =
    "Windows-to-Windows is not supported yet. Pair a Windows PC with a Linux PC.";
pub const LINUX_TO_LINUX: &str =
    "Linux-to-Linux is not supported yet. Pair a Windows PC with a Linux PC.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Name,
    Find,
    Pair,
    Where,
    Share,
    Done,
}

impl Step {
    pub const ALL: [Step; 6] = [
        Step::Name,
        Step::Find,
        Step::Pair,
        Step::Where,
        Step::Share,
        Step::Done,
    ];

    /// 1-based.
    pub fn number(self) -> usize {
        Step::ALL.iter().position(|s| *s == self).unwrap_or(0) + 1
    }

    pub fn title(self) -> &'static str {
        match self {
            Step::Name => "Name this computer",
            Step::Find => "Find the other computer",
            Step::Pair => "Pair the two computers",
            Step::Where => "Where is it?",
            Step::Share => "What to share",
            Step::Done => "All done",
        }
    }

    fn after(self) -> Step {
        match self {
            Step::Name => Step::Find,
            Step::Find => Step::Pair,
            Step::Pair => Step::Where,
            Step::Where => Step::Share,
            Step::Share | Step::Done => Step::Done,
        }
    }

    fn before(self) -> Step {
        match self {
            Step::Name | Step::Find => Step::Name,
            Step::Pair => Step::Find,
            Step::Where => Step::Pair,
            Step::Share => Step::Where,
            Step::Done => Step::Share,
        }
    }
}

/// The computer being paired with.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Target {
    /// Known when it was picked from the list of computers found.
    pub device_id: Option<String>,
    pub name: String,
    pub os: String,
    /// `HOST[:PORT]` typed by hand.
    pub addr: Option<String>,
    /// Already paired before (picked from the list).
    pub already_paired: bool,
}

impl Target {
    pub fn label(&self) -> String {
        if !self.name.is_empty() {
            self.name.clone()
        } else if let Some(a) = &self.addr {
            a.clone()
        } else {
            "the other computer".into()
        }
    }
}

/// What the Pair screen is doing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Phase {
    /// The two big choices.
    Choose,
    /// "Show a PIN" was pressed, the engine has not answered yet.
    Starting,
    /// This computer shows a PIN and waits for the other one to type it.
    Showing {
        pin: String,
        seconds_left: u32,
        attempts_left: u32,
    },
    /// The six digit entry.
    Typing,
    /// `pair-join` is running.
    Joining,
    /// Something went wrong; the text says what to do.
    Failed(Explained),
    /// Pairing is locked for a while (too many wrong tries).
    Locked { seconds_left: u32 },
    /// Done.
    Paired,
}

#[derive(Clone, Debug)]
pub struct Wizard {
    /// The system this computer runs (decides which pairs are supported).
    pub local: Platform,
    pub step: Step,
    pub name: String,
    pub target: Option<Target>,
    /// The "Enter its address instead" field.
    pub addr_input: String,
    /// Seconds spent looking for computers.
    pub find_secs: u32,
    pub pin_input: String,
    pub phase: Phase,
    /// Wrong PINs typed on this computer in a row.
    pub wrong_tries: u32,
    pub paired: Option<Member>,
    pub side: Option<Placement>,
}

impl Wizard {
    pub fn new(name: &str) -> Wizard {
        Wizard {
            local: Platform::current(),
            step: Step::Name,
            name: name.to_string(),
            target: None,
            addr_input: String::new(),
            find_secs: 0,
            pin_input: String::new(),
            phase: Phase::Choose,
            wrong_tries: 0,
            paired: None,
            side: None,
        }
    }

    /// Open at `step` (resuming, or "Add a computer" from Setup, which starts at Find).
    pub fn at(name: &str, step: Step) -> Wizard {
        let mut w = Wizard::new(name);
        w.step = step;
        w
    }

    /// Resume point when the panel starts: nothing paired yet means the beginning; paired but the
    /// last screens were never reached means "Where is it?"; otherwise no wizard.
    pub fn resume_step(members: usize, setup_done: bool) -> Option<Step> {
        if members == 0 {
            Some(Step::Name)
        } else if !setup_done {
            Some(Step::Where)
        } else {
            None
        }
    }

    pub fn can_next(&self) -> bool {
        match self.step {
            Step::Name => !self.name.trim().is_empty(),
            Step::Find => self.target.is_some() && self.unsupported_pair().is_none(),
            Step::Pair => self.paired.is_some() && self.phase == Phase::Paired,
            Step::Where => self.side.is_some(),
            Step::Share => true,
            Step::Done => false,
        }
    }

    /// Why the chosen computer cannot be paired with this one, when it cannot: this phase only
    /// connects a Windows PC with a Linux PC. Typed addresses (system unknown) are not judged.
    pub fn unsupported_pair(&self) -> Option<&'static str> {
        let os = self.target.as_ref()?.os.to_ascii_lowercase();
        match (self.local, os.as_str()) {
            (Platform::Windows, "windows") => Some(WINDOWS_TO_WINDOWS),
            (Platform::Linux, "linux") => Some(LINUX_TO_LINUX),
            _ => None,
        }
    }

    pub fn next(&mut self) -> bool {
        if !self.can_next() {
            return false;
        }
        let from = self.step;
        self.step = from.after();
        if from == Step::Find {
            self.enter_pair();
        }
        true
    }

    /// Back is always possible except on the first screen.
    pub fn back(&mut self) -> bool {
        if self.step == Step::Name {
            return false;
        }
        self.step = self.step.before();
        if self.step == Step::Pair {
            self.enter_pair();
        }
        true
    }

    /// True when leaving the Pair screen must first cancel a PIN this computer is showing.
    pub fn needs_cancel(&self) -> bool {
        self.step == Step::Pair && matches!(self.phase, Phase::Showing { .. } | Phase::Starting)
    }

    fn enter_pair(&mut self) {
        self.pin_input.clear();
        self.wrong_tries = 0;
        let already = self.target.as_ref().is_some_and(|t| t.already_paired);
        if already {
            let t = self.target.clone().unwrap_or_default();
            self.paired = Some(Member {
                device_id: t.device_id.clone().unwrap_or_default(),
                name: t.name.clone(),
                os: t.os.clone(),
                ..Member::default()
            });
            self.phase = Phase::Paired;
        } else if self.paired.is_none() {
            self.phase = Phase::Choose;
        } else {
            self.phase = Phase::Paired;
        }
    }

    // ------------------------------------------------ Find

    /// Pick a computer from the list.
    pub fn choose_found(&mut self, device_id: &str, name: &str, os: &str, paired: bool) {
        self.target = Some(Target {
            device_id: Some(device_id.to_string()),
            name: name.to_string(),
            os: os.to_string(),
            addr: None,
            already_paired: paired,
        });
        self.paired = None;
    }

    /// Use the typed address. Returns false for an empty field.
    pub fn use_address(&mut self) -> bool {
        let a = self.addr_input.trim().to_string();
        if a.is_empty() || a.chars().any(char::is_whitespace) {
            return false;
        }
        self.target = Some(Target {
            device_id: None,
            name: String::new(),
            os: String::new(),
            addr: Some(a),
            already_paired: false,
        });
        self.paired = None;
        true
    }

    /// The "check these things" text shows when nothing was found for a while.
    pub fn empty_hint(&self, found: usize) -> bool {
        found == 0 && self.find_secs >= EMPTY_AFTER_S
    }

    // ------------------------------------------------ Pair

    pub fn choose_show(&mut self) {
        self.phase = Phase::Starting;
    }

    pub fn choose_type(&mut self) {
        self.pin_input.clear();
        self.phase = Phase::Typing;
    }

    /// Back to the two big choices.
    pub fn reset_pair(&mut self) {
        self.phase = Phase::Choose;
        self.pin_input.clear();
    }

    /// Keep only digits, at most six (typing and pasting).
    pub fn set_pin_input(&mut self, text: &str) {
        self.pin_input = text
            .chars()
            .filter(char::is_ascii_digit)
            .take(PIN_LEN)
            .collect();
    }

    pub fn pin_ready(&self) -> bool {
        self.pin_input.len() == PIN_LEN
    }

    /// The engine started a PIN window on this computer.
    pub fn pin_shown(&mut self, p: &PinShown) {
        self.phase = Phase::Showing {
            pin: p.pin.clone(),
            seconds_left: p.expires_in_s,
            attempts_left: MAX_TRIES,
        };
    }

    /// `pair-show` was refused.
    pub fn show_failed(&mut self, f: &Fail) {
        let ctx = self.ctx(Some(LOCK_SECONDS));
        if f.code == "locked" {
            self.phase = Phase::Locked {
                seconds_left: LOCK_SECONDS,
            };
        } else {
            self.phase = Phase::Failed(explain(&f.code, &ctx));
        }
    }

    /// A `pair-status` answer while a PIN is showing.
    pub fn status(&mut self, s: &PairStatus) {
        if !matches!(self.phase, Phase::Showing { .. } | Phase::Starting) {
            return;
        }
        match s.state {
            PairState::Waiting => {
                if let Phase::Showing {
                    pin,
                    seconds_left: _,
                    attempts_left: _,
                } = &self.phase
                {
                    self.phase = Phase::Showing {
                        pin: pin.clone(),
                        seconds_left: s.seconds_left,
                        attempts_left: s.attempts_left,
                    };
                }
            }
            PairState::Paired => {
                self.paired = Some(s.paired_with.clone().unwrap_or_else(|| {
                    let t = self.target.clone().unwrap_or_default();
                    Member {
                        device_id: t.device_id.unwrap_or_default(),
                        name: t.name,
                        os: t.os,
                        ..Member::default()
                    }
                }));
                self.phase = Phase::Paired;
            }
            PairState::Locked => {
                self.phase = Phase::Locked {
                    seconds_left: s.seconds_left.max(1),
                };
            }
            PairState::Expired => {
                self.phase = Phase::Failed(Explained {
                    text: "The PIN ran out of time. Show a new one.".into(),
                    next: Next::ShowPin,
                });
            }
            PairState::Idle => {
                // Cancelled or never started on the engine side: back to the choices.
                if matches!(self.phase, Phase::Showing { .. }) {
                    self.phase = Phase::Choose;
                }
            }
        }
    }

    /// The typed PIN goes out.
    pub fn join_started(&mut self) -> bool {
        if !self.pin_ready() {
            return false;
        }
        self.phase = Phase::Joining;
        true
    }

    fn ctx(&self, wait_s: Option<u32>) -> ErrCtx {
        ErrCtx {
            tries_left: Some(MAX_TRIES.saturating_sub(self.wrong_tries)),
            wait_s,
            other: self
                .target
                .as_ref()
                .map(Target::label)
                .filter(|l| l != "the other computer"),
        }
    }

    /// `pair-join` finished.
    pub fn join_result(&mut self, r: Result<Member, Fail>) {
        match r {
            Ok(m) => {
                self.paired = Some(m);
                self.phase = Phase::Paired;
                self.wrong_tries = 0;
            }
            Err(f) => match f.code.as_str() {
                "wrong_pin" => {
                    self.wrong_tries += 1;
                    self.pin_input.clear();
                    if self.wrong_tries >= MAX_TRIES {
                        self.phase = Phase::Locked {
                            seconds_left: LOCK_SECONDS,
                        };
                    } else {
                        self.phase = Phase::Failed(explain("wrong_pin", &self.ctx(None)));
                    }
                }
                "locked" => {
                    self.phase = Phase::Locked {
                        seconds_left: LOCK_SECONDS,
                    };
                }
                "already_paired" => {
                    // Fine: carry on as if it had just worked.
                    let t = self.target.clone().unwrap_or_default();
                    self.paired = Some(Member {
                        device_id: t.device_id.unwrap_or_default(),
                        name: t.name,
                        os: t.os,
                        ..Member::default()
                    });
                    self.phase = Phase::Paired;
                }
                code => {
                    self.phase = Phase::Failed(explain(code, &self.ctx(None)));
                }
            },
        }
    }

    /// One second passed (the screen calls this once a second while it is open).
    pub fn tick(&mut self) {
        if self.step == Step::Find {
            self.find_secs += 1;
        }
        match &mut self.phase {
            Phase::Locked { seconds_left } => {
                if *seconds_left > 0 {
                    *seconds_left -= 1;
                }
                if *seconds_left == 0 {
                    self.wrong_tries = 0;
                    self.phase = Phase::Choose;
                }
            }
            Phase::Showing { seconds_left, .. } => {
                *seconds_left = seconds_left.saturating_sub(1);
            }
            _ => {}
        }
    }

    // ------------------------------------------------ Where

    pub fn choose_side(&mut self, s: Placement) {
        self.side = Some(s);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Tests assume this computer is a Windows PC and the other one is Linux.
    fn win_wizard(step: Option<Step>, name: &str) -> Wizard {
        let mut w = match step {
            Some(s) => Wizard::at(name, s),
            None => Wizard::new(name),
        };
        w.local = Platform::Windows;
        w
    }

    #[test]
    fn same_system_pairs_are_refused() {
        for (local, os, msg) in [
            (Platform::Windows, "windows", WINDOWS_TO_WINDOWS),
            (Platform::Linux, "linux", LINUX_TO_LINUX),
        ] {
            let mut w = Wizard::at("PC-Tim", Step::Find);
            w.local = local;
            w.choose_found("c1f37a90be24d815", "other", os, false);
            assert_eq!(w.unsupported_pair(), Some(msg));
            assert!(!w.can_next() && !w.next(), "{os}-to-{os} must not go on");
            assert_eq!(w.step, Step::Find);
            // Picking a Windows-to-Linux computer clears it.
            w.choose_found("8c41e07a9b2d3f10", "mixed", local.other().os_name(), false);
            assert_eq!(w.unsupported_pair(), None);
            assert!(w.can_next());
        }
        // A typed address has no known system: allowed.
        let mut w = Wizard::at("PC-Tim", Step::Find);
        w.addr_input = "10.0.0.2".into();
        assert!(w.use_address() && w.can_next());
    }

    fn member(name: &str) -> Member {
        Member {
            device_id: "8c41e07a9b2d3f10".into(),
            name: name.into(),
            os: "linux".into(),
            ..Member::default()
        }
    }

    fn paired_wizard() -> Wizard {
        let mut w = win_wizard(None, "PC-Tim");
        assert!(w.next());
        w.choose_found("8c41e07a9b2d3f10", "linux-ai", "linux", false);
        assert!(w.next());
        w
    }

    #[test]
    fn happy_path_walks_every_step() {
        let mut w = win_wizard(None, "PC-Tim");
        assert_eq!(w.step, Step::Name);
        assert!(w.can_next());
        assert!(w.next());
        assert_eq!(w.step, Step::Find);
        assert!(!w.can_next() && !w.next(), "needs a computer first");
        w.choose_found("8c41e07a9b2d3f10", "linux-ai", "linux", false);
        assert!(w.next());
        assert_eq!(w.step, Step::Pair);
        assert_eq!(w.phase, Phase::Choose);
        assert!(!w.can_next(), "cannot skip pairing");
        w.choose_type();
        w.set_pin_input("482 913");
        assert_eq!(w.pin_input, "482913");
        assert!(w.join_started());
        w.join_result(Ok(member("linux-ai")));
        assert_eq!(w.phase, Phase::Paired);
        assert!(w.next());
        assert_eq!(w.step, Step::Where);
        assert!(!w.can_next(), "must pick a side");
        w.choose_side(Placement::Left);
        assert!(w.next());
        assert_eq!(w.step, Step::Share);
        assert!(w.next());
        assert_eq!(w.step, Step::Done);
        assert!(!w.can_next() && !w.next());
    }

    #[test]
    fn empty_name_blocks_the_first_step_and_back_never_dead_ends() {
        let mut w = Wizard::new("   ");
        assert!(!w.can_next());
        assert!(!w.back(), "nothing before the first screen");
        w.name = "Desk".into();
        let mut w2 = paired_wizard();
        // Every later screen can go back to the one before it.
        w2.step = Step::Done;
        let mut seen = vec![w2.step];
        while w2.back() {
            seen.push(w2.step);
        }
        assert_eq!(
            seen,
            vec![
                Step::Done,
                Step::Share,
                Step::Where,
                Step::Pair,
                Step::Find,
                Step::Name
            ]
        );
    }

    #[test]
    fn going_back_keeps_what_was_paired() {
        let mut w = paired_wizard();
        w.choose_type();
        w.set_pin_input("111111");
        w.join_started();
        w.join_result(Ok(member("linux-ai")));
        assert!(w.next());
        assert!(w.back());
        assert_eq!(w.step, Step::Pair);
        assert_eq!(w.phase, Phase::Paired, "no second pairing needed");
        assert!(w.can_next());
    }

    #[test]
    fn typed_address_becomes_a_target() {
        let mut w = win_wizard(Some(Step::Find), "PC-Tim");
        assert!(!w.use_address());
        w.addr_input = "192.168.50.45".into();
        assert!(w.use_address());
        let t = w.target.clone().unwrap();
        assert_eq!(t.addr.as_deref(), Some("192.168.50.45"));
        assert_eq!(t.label(), "192.168.50.45");
        w.addr_input = "has space".into();
        assert!(!w.use_address());
    }

    #[test]
    fn empty_hint_after_five_seconds() {
        let mut w = win_wizard(Some(Step::Find), "PC-Tim");
        for _ in 0..4 {
            w.tick();
        }
        assert!(!w.empty_hint(0));
        w.tick();
        assert!(w.empty_hint(0));
        assert!(!w.empty_hint(1), "never when something was found");
    }

    #[test]
    fn showing_a_pin_follows_the_engine() {
        let mut w = paired_wizard();
        w.choose_show();
        assert!(w.needs_cancel());
        w.pin_shown(&PinShown {
            pin: "482913".into(),
            expires_in_s: 120,
        });
        w.status(&PairStatus {
            state: PairState::Waiting,
            paired_with: None,
            attempts_left: 2,
            seconds_left: 97,
        });
        assert_eq!(
            w.phase,
            Phase::Showing {
                pin: "482913".into(),
                seconds_left: 97,
                attempts_left: 2
            }
        );
        w.tick();
        assert!(matches!(
            w.phase,
            Phase::Showing {
                seconds_left: 96,
                ..
            }
        ));
        w.status(&PairStatus {
            state: PairState::Paired,
            paired_with: Some(member("linux-ai")),
            attempts_left: 0,
            seconds_left: 0,
        });
        assert_eq!(w.phase, Phase::Paired);
        assert_eq!(w.paired.as_ref().unwrap().name, "linux-ai");
        assert!(!w.needs_cancel());
        assert!(w.can_next());
    }

    #[test]
    fn showing_ends_in_expired_locked_or_cancelled() {
        let mk = || {
            let mut w = paired_wizard();
            w.choose_show();
            w.pin_shown(&PinShown {
                pin: "000000".into(),
                expires_in_s: 120,
            });
            w
        };
        let st = |state, secs| PairStatus {
            state,
            paired_with: None,
            attempts_left: 0,
            seconds_left: secs,
        };
        let mut w = mk();
        w.status(&st(PairState::Expired, 0));
        match &w.phase {
            Phase::Failed(e) => assert_eq!(e.next, Next::ShowPin),
            p => panic!("{p:?}"),
        }
        let mut w = mk();
        w.status(&st(PairState::Locked, 41));
        assert_eq!(w.phase, Phase::Locked { seconds_left: 41 });
        let mut w = mk();
        w.status(&st(PairState::Idle, 0));
        assert_eq!(w.phase, Phase::Choose);
        // A stale answer after the screen moved on is ignored.
        let mut w = paired_wizard();
        w.choose_type();
        w.status(&st(PairState::Expired, 0));
        assert_eq!(w.phase, Phase::Typing);
    }

    #[test]
    fn wrong_pin_counts_tries_then_locks() {
        let mut w = paired_wizard();
        w.choose_type();
        let wrong = || Fail::new("wrong_pin", "x");
        w.set_pin_input("111111");
        w.join_started();
        w.join_result(Err(wrong()));
        match &w.phase {
            Phase::Failed(e) => {
                assert!(e.text.contains("2 tries left"), "{}", e.text);
                assert!(e.text.contains("linux-ai"));
                assert_eq!(e.next, Next::Retry);
            }
            p => panic!("{p:?}"),
        }
        assert!(w.pin_input.is_empty(), "the wrong PIN is cleared");
        w.choose_type();
        w.set_pin_input("222222");
        w.join_started();
        w.join_result(Err(wrong()));
        match &w.phase {
            Phase::Failed(e) => assert!(e.text.contains("1 try left"), "{}", e.text),
            p => panic!("{p:?}"),
        }
        w.choose_type();
        w.set_pin_input("333333");
        w.join_started();
        w.join_result(Err(wrong()));
        assert_eq!(
            w.phase,
            Phase::Locked {
                seconds_left: LOCK_SECONDS
            }
        );
        // The lock counts down and then offers the choices again.
        for _ in 0..LOCK_SECONDS {
            w.tick();
        }
        assert_eq!(w.phase, Phase::Choose);
        assert_eq!(w.wrong_tries, 0);
    }

    #[test]
    fn every_join_error_leads_somewhere_sensible() {
        for (code, next) in [
            ("not_accepting", Next::Retry),
            ("unreachable", Next::Checker),
            ("timeout", Next::Retry),
            ("unknown_device", Next::Address),
            ("pairing_failed", Next::ShowPin),
            ("busy", Next::Retry),
            ("bad_request", Next::Retry),
            ("no_agent", Next::Start),
        ] {
            let mut w = paired_wizard();
            w.choose_type();
            w.set_pin_input("123456");
            w.join_started();
            w.join_result(Err(Fail::new(code, "engine words")));
            match &w.phase {
                Phase::Failed(e) => assert_eq!(e.next, next, "{code}"),
                p => panic!("{code}: {p:?}"),
            }
        }
        let mut w = paired_wizard();
        w.join_result(Err(Fail::new("locked", "x")));
        assert!(matches!(w.phase, Phase::Locked { .. }));
        w.join_result(Err(Fail::new("already_paired", "x")));
        assert_eq!(w.phase, Phase::Paired, "already paired is not an error");
        assert!(w.can_next());
    }

    #[test]
    fn show_refused_while_locked() {
        let mut w = paired_wizard();
        w.choose_show();
        w.show_failed(&Fail::new("locked", "x"));
        assert!(matches!(w.phase, Phase::Locked { .. }));
        let mut w = paired_wizard();
        w.choose_show();
        w.show_failed(&Fail::new("busy", "x"));
        assert!(matches!(w.phase, Phase::Failed(_)));
    }

    #[test]
    fn already_paired_computer_skips_the_pin() {
        let mut w = win_wizard(Some(Step::Find), "PC-Tim");
        w.choose_found("8c41e07a9b2d3f10", "linux-ai", "linux", true);
        assert!(w.next());
        assert_eq!(w.phase, Phase::Paired);
        assert!(w.can_next());
        assert_eq!(w.paired.as_ref().unwrap().device_id, "8c41e07a9b2d3f10");
    }

    #[test]
    fn pin_entry_accepts_digits_only() {
        let mut w = Wizard::new("x");
        w.set_pin_input("12a3-4567890");
        assert_eq!(w.pin_input, "123456");
        assert!(w.pin_ready());
        w.set_pin_input("12");
        assert!(!w.pin_ready() && !w.join_started());
    }

    #[test]
    fn resume_points() {
        assert_eq!(Wizard::resume_step(0, false), Some(Step::Name));
        assert_eq!(Wizard::resume_step(0, true), Some(Step::Name));
        assert_eq!(Wizard::resume_step(1, false), Some(Step::Where));
        assert_eq!(Wizard::resume_step(2, true), None);
    }

    #[test]
    fn step_numbers_and_titles() {
        assert_eq!(Step::Name.number(), 1);
        assert_eq!(Step::Done.number(), 6);
        for s in Step::ALL {
            assert!(!s.title().is_empty());
        }
    }
}

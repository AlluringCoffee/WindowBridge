//! Tiny Markdown renderer: `#`/`##` headings, paragraphs, `-` bullets, `1.` items, `**bold**`
//! and `` `code` `` inline.

use crate::theme;
use egui::text::{LayoutJob, TextFormat};
use egui::{FontFamily, FontId, RichText, Ui};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Block {
    H1(String),
    H2(String),
    Para(String),
    Bullet(String),
    Numbered(String, String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Span {
    pub text: String,
    pub bold: bool,
    pub code: bool,
}

pub fn parse(src: &str) -> Vec<Block> {
    let mut out = Vec::new();
    let mut para = String::new();
    let flush = |para: &mut String, out: &mut Vec<Block>| {
        if !para.is_empty() {
            out.push(Block::Para(std::mem::take(para)));
        }
    };
    for line in src.lines() {
        let t = line.trim_end();
        if t.trim().is_empty() {
            flush(&mut para, &mut out);
        } else if let Some(h) = t.strip_prefix("## ") {
            flush(&mut para, &mut out);
            out.push(Block::H2(h.trim().to_string()));
        } else if let Some(h) = t.strip_prefix("# ") {
            flush(&mut para, &mut out);
            out.push(Block::H1(h.trim().to_string()));
        } else if let Some(b) = t.trim_start().strip_prefix("- ") {
            flush(&mut para, &mut out);
            out.push(Block::Bullet(b.trim().to_string()));
        } else if let Some((n, rest)) = numbered(t.trim_start()) {
            flush(&mut para, &mut out);
            out.push(Block::Numbered(n, rest.trim().to_string()));
        } else {
            if !para.is_empty() {
                para.push(' ');
            }
            para.push_str(t.trim());
        }
    }
    flush(&mut para, &mut out);
    out
}

fn numbered(t: &str) -> Option<(String, &str)> {
    let digits: String = t.chars().take_while(char::is_ascii_digit).collect();
    if digits.is_empty() {
        return None;
    }
    t[digits.len()..].strip_prefix(". ").map(|r| (digits, r))
}

/// Split inline `**bold**` and `` `code` `` into spans.
pub fn spans(s: &str) -> Vec<Span> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let (mut bold, mut code) = (false, false);
    let mut chars = s.chars().peekable();
    let push = |cur: &mut String, out: &mut Vec<Span>, bold: bool, code: bool| {
        if !cur.is_empty() {
            out.push(Span {
                text: std::mem::take(cur),
                bold,
                code,
            });
        }
    };
    while let Some(c) = chars.next() {
        if c == '*' && chars.peek() == Some(&'*') && !code {
            chars.next();
            push(&mut cur, &mut out, bold, code);
            bold = !bold;
        } else if c == '`' {
            push(&mut cur, &mut out, bold, code);
            code = !code;
        } else {
            cur.push(c);
        }
    }
    push(&mut cur, &mut out, bold, code);
    out
}

fn job(text: &str, size: f32, base: egui::Color32) -> LayoutJob {
    let mut j = LayoutJob::default();
    for s in spans(text) {
        let (family, colour) = if s.code {
            (FontFamily::Monospace, theme::ACCENT)
        } else if s.bold {
            (FontFamily::Proportional, egui::Color32::WHITE)
        } else {
            (FontFamily::Proportional, base)
        };
        let mut f = TextFormat::simple(FontId::new(size, family), colour);
        if s.bold {
            f.underline = egui::Stroke::NONE;
        }
        j.append(&s.text, 0.0, f);
    }
    j.wrap.max_width = f32::INFINITY;
    j
}

pub fn render(ui: &mut Ui, src: &str) {
    for b in parse(src) {
        match b {
            Block::H1(t) => {
                ui.add_space(2.0);
                ui.label(RichText::new(t).size(28.0).strong());
                ui.add_space(2.0);
            }
            Block::H2(t) => {
                ui.add_space(10.0);
                ui.label(RichText::new(t).size(20.0).strong().color(theme::ACCENT));
            }
            Block::Para(t) => {
                let mut j = job(&t, 16.0, theme::TEXT);
                j.wrap.max_width = ui.available_width();
                ui.add(egui::Label::new(j).wrap());
            }
            Block::Bullet(t) => item(ui, "\u{2022}", &t),
            Block::Numbered(n, t) => item(ui, &format!("{n}."), &t),
        }
    }
}

fn item(ui: &mut Ui, marker: &str, text: &str) {
    ui.horizontal_top(|ui| {
        ui.add_space(8.0);
        ui.label(RichText::new(marker).color(theme::ACCENT).strong());
        let mut j = job(text, 16.0, theme::TEXT);
        j.wrap.max_width = (ui.available_width() - 4.0).max(50.0);
        ui.add(egui::Label::new(j).wrap());
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks() {
        let b = parse(
            "# Title\n\nsome text\nmore text\n\n## Part\n- one\n- two **b**\n1. first\n2. second\n",
        );
        assert_eq!(b[0], Block::H1("Title".into()));
        assert_eq!(b[1], Block::Para("some text more text".into()));
        assert_eq!(b[2], Block::H2("Part".into()));
        assert_eq!(b[3], Block::Bullet("one".into()));
        assert_eq!(b[4], Block::Bullet("two **b**".into()));
        assert_eq!(b[5], Block::Numbered("1".into(), "first".into()));
        assert_eq!(b.len(), 7);
    }

    #[test]
    fn inline() {
        let s = spans("a **bold** and `code` end");
        assert_eq!(s.len(), 5);
        assert!(s[1].bold && !s[1].code);
        assert!(s[3].code);
        assert_eq!(s[4].text, " end");
    }

    #[test]
    fn instructions_file_parses() {
        let b = parse(include_str!("../assets/instructions.md"));
        assert!(b.len() > 20);
        assert!(matches!(b[0], Block::H1(_)));
    }
}

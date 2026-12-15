//! A small Markdown view for agent replies in the window: headings, bullet and numbered lists, code
//! blocks, **bold**, *italic* and `code`. Anything else shows as plain text.

use eframe::egui::{self, text::LayoutJob, Color32, CornerRadius, FontId, Frame, Margin, TextFormat};

#[derive(Debug, Clone, PartialEq)]
pub enum Block {
    Paragraph(String),
    Heading(u8, String),
    /// Nesting level, marker ("•" or "2."), text.
    Item(usize, String, String),
    Code(String),
}

/// Splits Markdown into blocks; lines of one paragraph are joined with a space.
pub fn blocks(text: &str) -> Vec<Block> {
    let mut out = Vec::new();
    let mut para: Vec<&str> = Vec::new();
    let flush = |para: &mut Vec<&str>, out: &mut Vec<Block>| {
        if !para.is_empty() {
            out.push(Block::Paragraph(para.join(" ")));
            para.clear();
        }
    };
    let mut lines = text.lines();
    while let Some(line) = lines.next() {
        let t = line.trim_start();
        if t.starts_with("```") {
            flush(&mut para, &mut out);
            let mut code = Vec::new();
            for l in lines.by_ref() {
                if l.trim_start().starts_with("```") {
                    break;
                }
                code.push(l);
            }
            out.push(Block::Code(code.join("\n")));
            continue;
        }
        if t.is_empty() {
            flush(&mut para, &mut out);
            continue;
        }
        let hashes = t.chars().take_while(|c| *c == '#').count();
        if (1..=6).contains(&hashes) && t[hashes..].starts_with(' ') {
            flush(&mut para, &mut out);
            out.push(Block::Heading(hashes as u8, t[hashes..].trim().to_owned()));
            continue;
        }
        let level = (line.len() - t.len()) / 2;
        if let Some(rest) = t.strip_prefix("- ").or_else(|| t.strip_prefix("* ")).or_else(|| t.strip_prefix("+ ")) {
            flush(&mut para, &mut out);
            out.push(Block::Item(level, "\u{2022}".into(), rest.trim().to_owned()));
            continue;
        }
        let digits = t.chars().take_while(|c| c.is_ascii_digit()).count();
        if digits > 0 && (t[digits..].starts_with(". ") || t[digits..].starts_with(") ")) {
            flush(&mut para, &mut out);
            out.push(Block::Item(level, format!("{}.", &t[..digits]), t[digits + 2..].trim().to_owned()));
            continue;
        }
        para.push(t);
    }
    flush(&mut para, &mut out);
    out
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Style {
    Plain,
    Bold,
    Italic,
    Code,
}

/// Splits one block's text into styled runs.
pub fn runs(s: &str) -> Vec<(Style, String)> {
    let mut out: Vec<(Style, String)> = Vec::new();
    let mut plain = String::new();
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0;
    let find = |from: usize, pat: &[char]| -> Option<usize> {
        (from..chars.len().saturating_sub(pat.len() - 1)).find(|&j| chars[j..j + pat.len()] == *pat)
    };
    while i < chars.len() {
        let (style, open, close): (Style, &[char], &[char]) = match chars[i] {
            '`' => (Style::Code, &['`'], &['`']),
            '*' if chars.get(i + 1) == Some(&'*') => (Style::Bold, &['*', '*'], &['*', '*']),
            '*' => (Style::Italic, &['*'], &['*']),
            _ => {
                plain.push(chars[i]);
                i += 1;
                continue;
            }
        };
        let start = i + open.len();
        let body_ok = chars.get(start).is_some_and(|c| !c.is_whitespace());
        match find(start, close).filter(|&end| body_ok && end > start && !chars[end - 1].is_whitespace()) {
            Some(end) => {
                if !plain.is_empty() {
                    out.push((Style::Plain, std::mem::take(&mut plain)));
                }
                out.push((style, chars[start..end].iter().collect()));
                i = end + close.len();
            }
            None => {
                plain.extend(open.iter());
                i = start;
            }
        }
    }
    if !plain.is_empty() {
        out.push((Style::Plain, plain));
    }
    out
}

fn job(text: &str, size: f32, colour: Color32, bold_all: bool, width: f32) -> LayoutJob {
    let mut job = LayoutJob::default();
    job.wrap.max_width = width;
    for (style, t) in runs(text) {
        let mut f = TextFormat { font_id: FontId::proportional(size), color: colour, ..Default::default() };
        match style {
            Style::Bold => f.color = Color32::WHITE,
            Style::Italic => f.italics = true,
            Style::Code => {
                f.font_id = FontId::monospace(size - 1.0);
                f.background = Color32::from_rgb(0x1F, 0x29, 0x37);
            }
            Style::Plain => {}
        }
        if bold_all {
            f.color = Color32::WHITE;
        }
        job.append(&t, 0.0, f);
    }
    job
}

/// Draws `text` as Markdown.
pub fn show(ui: &mut egui::Ui, text: &str, colour: Color32) {
    let width = ui.available_width();
    for b in blocks(text) {
        match b {
            Block::Paragraph(t) => {
                ui.add(egui::Label::new(job(&t, 13.5, colour, false, width)).selectable(true));
                ui.add_space(3.0);
            }
            Block::Heading(level, t) => {
                ui.add_space(4.0);
                ui.add(egui::Label::new(job(&t, if level <= 2 { 16.0 } else { 14.5 }, colour, true, width)).selectable(true));
                ui.add_space(2.0);
            }
            Block::Item(level, marker, t) => {
                ui.horizontal_top(|ui| {
                    ui.add_space(4.0 + level as f32 * 14.0);
                    ui.label(egui::RichText::new(marker).size(13.5).color(colour));
                    let w = ui.available_width();
                    ui.add(egui::Label::new(job(&t, 13.5, colour, false, w)).selectable(true));
                });
            }
            Block::Code(code) => {
                Frame::default()
                    .fill(Color32::from_rgb(0x11, 0x18, 0x27))
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(Margin::symmetric(10, 8))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        egui::ScrollArea::horizontal().id_salt(code.len() ^ code.lines().count()).show(ui, |ui| {
                            ui.add(egui::Label::new(egui::RichText::new(code).monospace().size(12.0).color(colour)).extend().selectable(true));
                        });
                    });
                ui.add_space(3.0);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_are_found() {
        let b = blocks("# Plan\n\nFirst line\nsecond line.\n\n- one\n  - nested\n2. two\n\n```rust\nfn main() {}\n```\nAfter.");
        assert_eq!(
            b,
            vec![
                Block::Heading(1, "Plan".into()),
                Block::Paragraph("First line second line.".into()),
                Block::Item(0, "\u{2022}".into(), "one".into()),
                Block::Item(1, "\u{2022}".into(), "nested".into()),
                Block::Item(0, "2.".into(), "two".into()),
                Block::Code("fn main() {}".into()),
                Block::Paragraph("After.".into()),
            ]
        );
    }

    #[test]
    fn inline_styles_are_found_and_stray_marks_kept() {
        assert_eq!(
            runs("Run **cargo test** in `rust/` then *check* 2 * 3."),
            vec![
                (Style::Plain, "Run ".into()),
                (Style::Bold, "cargo test".into()),
                (Style::Plain, " in ".into()),
                (Style::Code, "rust/".into()),
                (Style::Plain, " then ".into()),
                (Style::Italic, "check".into()),
                (Style::Plain, " 2 * 3.".into()),
            ]
        );
        assert_eq!(runs("a ** b"), vec![(Style::Plain, "a ** b".into())]);
    }
}

//! Terminal output: colors, a spinner, and a tiny streaming markdown renderer.

use std::io::{IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

static COLOR: OnceLock<bool> = OnceLock::new();

pub fn color_on() -> bool {
    *COLOR.get_or_init(|| std::env::var_os("NO_COLOR").is_none() && std::io::stdout().is_terminal())
}

macro_rules! style {
    ($name:ident, $code:expr) => {
        pub fn $name() -> &'static str {
            if color_on() { $code } else { "" }
        }
    };
}
style!(reset, "\x1b[0m");
style!(bold, "\x1b[1m");
style!(dim, "\x1b[2m");
style!(italic, "\x1b[3m");
style!(red, "\x1b[31m");
style!(green, "\x1b[32m");
style!(yellow, "\x1b[33m");
style!(blue, "\x1b[34m");
style!(magenta, "\x1b[35m");
style!(cyan, "\x1b[36m");
style!(gray, "\x1b[90m");

pub fn out(s: &str) {
    let mut o = std::io::stdout().lock();
    let _ = o.write_all(s.as_bytes());
    let _ = o.flush();
}

pub static PRINT_MODE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Print a dim status line (to stderr so `-p` output stays clean).
pub fn note(s: &str) {
    eprintln!("{}{}{}", dim(), s, reset());
}

pub fn warn(s: &str) {
    eprintln!("{}{}{}", yellow(), s, reset());
}

pub fn error(s: &str) {
    eprintln!("{}✗ {}{}", red(), s, reset());
}

/// Set by the TUI on resize so clipped/diffed text fits the screen.
pub static WIDTH: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

pub fn term_width() -> usize {
    match WIDTH.load(Ordering::Relaxed) {
        0 => std::env::var("COLUMNS").ok().and_then(|c| c.parse().ok()).unwrap_or(100),
        w => w,
    }
}

/// Truncate to `n` chars, adding an ellipsis.
/// Remove ANSI escape sequences (CSI and OSC) and other control characters.
pub fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c == '\x1b' {
            match it.next() {
                Some('[') => {
                    while let Some(c) = it.next() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    while let Some(c) = it.next() {
                        if c == '\x07' || (c == '\x1b' && it.next_if_eq(&'\\').is_some()) {
                            break;
                        }
                    }
                }
                _ => {}
            }
        } else if c == '\t' {
            out.push_str("    ");
        } else if !c.is_control() {
            out.push(c);
        }
    }
    out
}

pub fn clip(s: &str, n: usize) -> String {
    let one_line: String = s.split('\n').next().unwrap_or("").to_string();
    let multi = s.contains('\n');
    if one_line.chars().count() > n {
        format!("{}…", one_line.chars().take(n.saturating_sub(1)).collect::<String>())
    } else if multi {
        format!("{one_line} …")
    } else {
        one_line
    }
}

pub struct Spinner {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Spinner {
    pub fn start(label: &str) -> Spinner {
        let stop = Arc::new(AtomicBool::new(false));
        let enabled = std::io::stderr().is_terminal();
        let s2 = stop.clone();
        let label = label.to_string();
        let handle = std::thread::spawn(move || {
            if !enabled {
                return;
            }
            const FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
            let t0 = Instant::now();
            let mut i = 0;
            while !s2.load(Ordering::Relaxed) {
                let secs = t0.elapsed().as_secs();
                eprint!(
                    "\r{}{} {}… {}s · ctrl-c to interrupt{}\x1b[K",
                    magenta(),
                    FRAMES[i % FRAMES.len()],
                    label,
                    secs,
                    reset()
                );
                let _ = std::io::stderr().flush();
                i += 1;
                std::thread::sleep(Duration::from_millis(90));
            }
            eprint!("\r\x1b[K");
            let _ = std::io::stderr().flush();
        });
        Spinner { stop, handle: Some(handle) }
    }

    pub fn stop(mut self) {
        self.halt();
    }

    fn halt(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for Spinner {
    fn drop(&mut self) {
        self.halt();
    }
}

/// Streaming markdown → ANSI. Handles fences, headings, bullets, tables, `code` and **bold**.
/// Buffers only the few characters needed to disambiguate markup.
#[derive(Default)]
pub struct Md {
    buf: String,
    line_start: bool,
    in_fence: bool,
    bold: bool,
    code: bool,
    heading: bool,
    started: bool,
    /// Rows of a table being collected; drawn once the table ends.
    table: Vec<String>,
}

impl Md {
    pub fn new() -> Md {
        Md { line_start: true, ..Default::default() }
    }

    pub fn feed(&mut self, s: &str) -> String {
        self.buf.push_str(s);
        self.drain(false)
    }

    pub fn finish(&mut self) -> String {
        let mut o = self.drain(true);
        if !self.table.is_empty() {
            o.push_str(&render_table(&std::mem::take(&mut self.table)));
        }
        if self.bold || self.code || self.heading || self.in_fence {
            o.push_str(reset());
        }
        if self.started && !self.line_start {
            o.push('\n');
        }
        *self = Md::new();
        o
    }

    fn restyle(&self, o: &mut String) {
        o.push_str(reset());
        if self.heading {
            o.push_str(bold());
            o.push_str(cyan());
        }
        if self.bold {
            o.push_str(bold());
        }
        if self.code {
            o.push_str(cyan());
        }
    }

    fn drain(&mut self, fin: bool) -> String {
        let mut o = String::new();
        if !self.buf.is_empty() {
            self.started = true;
        }
        loop {
            if self.buf.is_empty() {
                break;
            }
            if self.line_start && !self.in_fence {
                if self.buf.starts_with('|') {
                    match self.buf.find('\n') {
                        Some(nl) => {
                            let line = self.buf[..nl].to_string();
                            self.buf.drain(..=nl);
                            self.table.push(line);
                            continue;
                        }
                        None if fin => {
                            self.table.push(std::mem::take(&mut self.buf));
                            break;
                        }
                        None => break,
                    }
                }
                if !self.table.is_empty() {
                    o.push_str(&render_table(&std::mem::take(&mut self.table)));
                }
            }
            if self.line_start {
                let b = self.buf.as_str();
                if b.starts_with("```") {
                    match b.find('\n') {
                        Some(nl) => {
                            let line = &b[..nl];
                            self.in_fence = !self.in_fence;
                            o.push_str(gray());
                            o.push_str(line);
                            o.push_str(reset());
                            o.push('\n');
                            self.buf.drain(..=nl);
                            continue;
                        }
                        None if fin => {
                            o.push_str(gray());
                            o.push_str(b);
                            o.push_str(reset());
                            self.buf.clear();
                            self.line_start = false;
                            break;
                        }
                        None => break,
                    }
                }
                if !fin && "```".starts_with(b) {
                    break; // might become a fence
                }
                if self.in_fence {
                    self.line_start = false;
                    continue;
                }
                if b.starts_with('#') {
                    let hashes = b.chars().take_while(|c| *c == '#').count();
                    match b[hashes..].chars().next() {
                        None if !fin => break,
                        Some(' ') => {
                            self.heading = true;
                            self.buf.drain(..hashes + 1);
                            self.line_start = false;
                            self.restyle(&mut o);
                            continue;
                        }
                        _ => {}
                    }
                }
                if !fin && (b == "-" || b == "*") {
                    break;
                }
                if b.starts_with("- ") || b.starts_with("* ") {
                    o.push_str("• ");
                    self.buf.drain(..2);
                }
                self.line_start = false;
                continue;
            }
            if self.in_fence {
                match self.buf.find('\n') {
                    Some(nl) => {
                        o.push_str(green());
                        o.push_str(&self.buf[..nl]);
                        o.push_str(reset());
                        o.push('\n');
                        self.buf.drain(..=nl);
                        self.line_start = true;
                    }
                    None => {
                        o.push_str(green());
                        o.push_str(&self.buf);
                        o.push_str(reset());
                        self.buf.clear();
                    }
                }
                continue;
            }
            let c = self.buf.chars().next().unwrap();
            match c {
                '\n' => {
                    self.buf.drain(..1);
                    if self.bold || self.code || self.heading {
                        self.bold = false;
                        self.code = false;
                        self.heading = false;
                        o.push_str(reset());
                    }
                    o.push('\n');
                    self.line_start = true;
                }
                '`' => {
                    self.buf.drain(..1);
                    self.code = !self.code;
                    self.restyle(&mut o);
                }
                '*' => {
                    let mut it = self.buf.chars();
                    it.next();
                    match it.next() {
                        Some('*') => {
                            self.buf.drain(..2);
                            self.bold = !self.bold;
                            self.restyle(&mut o);
                        }
                        Some(_) => {
                            self.buf.drain(..1);
                            o.push('*');
                        }
                        None if fin => {
                            self.buf.drain(..1);
                            o.push('*');
                        }
                        None => break,
                    }
                }
                _ => {
                    // copy a run of plain characters at once
                    let n = self
                        .buf
                        .find(|ch: char| ch == '\n' || ch == '`' || ch == '*')
                        .unwrap_or(self.buf.len());
                    o.push_str(&self.buf[..n]);
                    self.buf.drain(..n);
                }
            }
        }
        o
    }
}

// ---------------------------------------------------------------- tables

const BOLD: u8 = 1;
const CODE: u8 = 2;

fn split_row(line: &str) -> Vec<String> {
    let t = line.trim();
    let t = t.strip_prefix('|').unwrap_or(t);
    let t = if t.ends_with('|') && !t.ends_with("\\|") { &t[..t.len() - 1] } else { t };
    let mut cells = vec![String::new()];
    let mut it = t.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            '\\' if it.peek() == Some(&'|') => {
                cells.last_mut().unwrap().push('|');
                it.next();
            }
            '|' => cells.push(String::new()),
            c => cells.last_mut().unwrap().push(c),
        }
    }
    cells.into_iter().map(|c| c.trim().to_string()).collect()
}

fn is_separator(cells: &[String]) -> bool {
    !cells.is_empty() && cells.iter().all(|c| c.contains('-') && c.chars().all(|ch| matches!(ch, '-' | ':' | ' ')))
}

/// Inline markup → characters tagged with styles.
fn styled(cell: &str) -> Vec<(char, u8)> {
    let mut out = vec![];
    let mut style = 0u8;
    let mut it = cell.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            '`' => style ^= CODE,
            '*' if it.peek() == Some(&'*') && style & CODE == 0 => {
                it.next();
                style ^= BOLD;
            }
            '\\' if it.peek().is_some_and(|n| n.is_ascii_punctuation()) => out.push((it.next().unwrap(), style)),
            c => out.push((c, style)),
        }
    }
    // "<br>" is common in model-written tables
    let s: String = out.iter().map(|(c, _)| *c).collect();
    if let Some(i) = s.find("<br>") {
        let n = s[..i].chars().count();
        out.splice(n..n + 4, [(' ', 0)]);
    }
    out
}

fn cw(c: char) -> usize {
    unicode_width::UnicodeWidthChar::width(c).unwrap_or(0)
}

fn width(cell: &[(char, u8)]) -> usize {
    cell.iter().map(|(c, _)| cw(*c)).sum()
}

/// Word-wrap a styled cell to `w` columns.
fn wrap_cell(cell: &[(char, u8)], w: usize) -> Vec<Vec<(char, u8)>> {
    let mut lines: Vec<Vec<(char, u8)>> = vec![];
    let mut cur: Vec<(char, u8)> = vec![];
    for word in cell.split(|(c, _)| *c == ' ').filter(|w| !w.is_empty()) {
        let ww = width(word);
        let cur_w = width(&cur);
        if !cur.is_empty() && cur_w + 1 + ww <= w {
            cur.push((' ', word[0].1));
            cur.extend_from_slice(word);
            continue;
        }
        if !cur.is_empty() {
            lines.push(std::mem::take(&mut cur));
        }
        // hard-split words longer than the column
        let mut part = vec![];
        for &(c, st) in word {
            if width(&part) + cw(c) > w && !part.is_empty() {
                lines.push(std::mem::take(&mut part));
            }
            part.push((c, st));
        }
        cur = part;
    }
    if !cur.is_empty() || lines.is_empty() {
        lines.push(cur);
    }
    lines
}

fn paint(o: &mut String, cell: &[(char, u8)], base: u8) {
    let mut cur = u8::MAX;
    for &(c, st) in cell {
        let st = st | base;
        if st != cur {
            o.push_str(reset());
            if st & BOLD != 0 {
                o.push_str(bold());
            }
            if st & CODE != 0 {
                o.push_str(cyan());
            }
            cur = st;
        }
        o.push(c);
    }
    o.push_str(reset());
}

/// Draw a markdown table with box-drawing borders, fitted to the terminal width.
pub fn render_table(lines: &[String]) -> String {
    let rows: Vec<Vec<String>> = lines.iter().map(|l| split_row(l)).collect();
    if rows.len() < 2 || !is_separator(&rows[1]) {
        // not really a table
        return lines.iter().map(|l| format!("{l}\n")).collect();
    }
    let aligns: Vec<u8> = rows[1]
        .iter()
        .map(|c| match (c.starts_with(':'), c.ends_with(':')) {
            (true, true) => b'c',
            (false, true) => b'r',
            _ => b'l',
        })
        .collect();
    let body: Vec<&Vec<String>> = std::iter::once(&rows[0]).chain(rows[2..].iter()).collect();
    let n = body.iter().map(|r| r.len()).max().unwrap_or(0).max(aligns.len());
    let cells: Vec<Vec<Vec<(char, u8)>>> =
        body.iter().map(|r| (0..n).map(|i| styled(r.get(i).map(|s| s.as_str()).unwrap_or(""))).collect()).collect();
    let mut widths: Vec<usize> = (0..n).map(|i| cells.iter().map(|r| width(&r[i])).max().unwrap_or(0).max(1)).collect();
    let avail = term_width().saturating_sub(3 * n + 1).max(3 * n);
    while widths.iter().sum::<usize>() > avail {
        let (i, w) = widths.iter().enumerate().max_by_key(|(_, w)| **w).map(|(i, w)| (i, *w)).unwrap();
        if w <= 3 {
            break;
        }
        widths[i] -= 1;
    }
    let border = |l: &str, m: &str, r: &str| {
        let segs: Vec<String> = widths.iter().map(|w| "─".repeat(w + 2)).collect();
        format!("{}{l}{}{r}{}\n", gray(), segs.join(m), reset())
    };
    let mut o = border("┌", "┬", "┐");
    for (ri, row) in cells.iter().enumerate() {
        let wrapped: Vec<Vec<Vec<(char, u8)>>> = row.iter().zip(&widths).map(|(c, w)| wrap_cell(c, *w)).collect();
        let height = wrapped.iter().map(|w| w.len()).max().unwrap_or(1);
        for k in 0..height {
            o.push_str(&format!("{}│{}", gray(), reset()));
            for (i, col) in wrapped.iter().enumerate() {
                let empty = vec![];
                let line = col.get(k).unwrap_or(&empty);
                let pad = widths[i].saturating_sub(width(line));
                let (left, right) = match aligns.get(i).copied().unwrap_or(b'l') {
                    b'r' => (pad, 0),
                    b'c' => (pad / 2, pad - pad / 2),
                    _ => (0, pad),
                };
                o.push(' ');
                o.push_str(&" ".repeat(left));
                paint(&mut o, line, if ri == 0 { BOLD } else { 0 });
                o.push_str(&" ".repeat(right));
                o.push_str(&format!(" {}│{}", gray(), reset()));
            }
            o.push('\n');
        }
        if ri == 0 {
            o.push_str(&border("├", "┼", "┤"));
        }
    }
    o.push_str(&border("└", "┴", "┘"));
    o
}

/// Lines of a tool preview shown until it's clicked open.
pub const PREVIEW_LINES: usize = 12;

/// The first PREVIEW_LINES of a preview, with "… N more lines" (`hint` added to that line).
pub fn clip_preview(p: &str, hint: &str) -> String {
    let lines: Vec<&str> = p.trim_end().lines().collect();
    if lines.len() <= PREVIEW_LINES + 1 {
        return p.trim_end().to_string();
    }
    let more = lines.len() - PREVIEW_LINES;
    format!("{}\n{}      … {more} more lines{hint}{}", lines[..PREVIEW_LINES].join("\n"), dim(), reset())
}

/// Minimal line diff (LCS) rendered with line numbers and 2 lines of context.
pub fn render_diff(old: &str, new: &str, first_line: usize, max_lines: usize) -> String {
    let a: Vec<&str> = old.lines().collect();
    let b: Vec<&str> = new.lines().collect();
    let (n, m) = (a.len(), b.len());
    if n * m > 4_000_000 {
        return format!("{}  (large change: -{} +{} lines){}\n", dim(), n, m, reset());
    }
    // lcs[i][j] = LCS length of a[i..], b[j..]
    let w = m + 1;
    let mut lcs = vec![0u32; (n + 1) * (m + 1)];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            lcs[i * w + j] = if a[i] == b[j] {
                lcs[(i + 1) * w + j + 1] + 1
            } else {
                lcs[(i + 1) * w + j].max(lcs[i * w + j + 1])
            };
        }
    }
    // ops: (' ' | '-' | '+', old_lineno, new_lineno, text)
    let mut ops: Vec<(char, usize, &str)> = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < n || j < m {
        if i < n && j < m && a[i] == b[j] {
            ops.push((' ', first_line + i, a[i]));
            i += 1;
            j += 1;
        } else if j < m && (i == n || lcs[i * w + j + 1] >= lcs[(i + 1) * w + j]) {
            ops.push(('+', first_line + j, b[j]));
            j += 1;
        } else {
            ops.push(('-', first_line + i, a[i]));
            i += 1;
        }
    }
    let changed: Vec<usize> = ops.iter().enumerate().filter(|(_, o)| o.0 != ' ').map(|(k, _)| k).collect();
    if changed.is_empty() {
        return format!("{}  (no changes){}\n", dim(), reset());
    }
    let near = |k: usize| changed.iter().any(|&c| c.abs_diff(k) <= 2);
    let mut s = String::new();
    let mut shown = 0;
    let mut gap = false;
    for (k, (op, ln, text)) in ops.iter().enumerate() {
        if !near(k) {
            gap = true;
            continue;
        }
        if gap && shown > 0 {
            s.push_str(&format!("{}     ⋮{}\n", dim(), reset()));
        }
        gap = false;
        if shown >= max_lines {
            let rest = ops.len() - k;
            s.push_str(&format!("{}     … {} more lines{}\n", dim(), rest, reset()));
            break;
        }
        let (col, sign) = match op {
            '+' => (green(), "+"),
            '-' => (red(), "-"),
            _ => (dim(), " "),
        };
        let t: String = text.chars().take(term_width().saturating_sub(10)).collect();
        s.push_str(&format!("{}{:>5} {} {}{}\n", col, ln, sign, t, reset()));
        shown += 1;
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tables() {
        let mut md = Md::new();
        let mut s = md.feed("Prices:\n| Model | In | Out |\n|:--|--:|:-:|\n| **opus** | `$4` | $20 |\n| a \\| b | 1 | 2 |\nafter\n");
        s.push_str(&md.finish());
        let expect = "Prices:
┌───────┬────┬─────┐
│ Model │ In │ Out │
├───────┼────┼─────┤
│ opus  │ $4 │ $20 │
│ a | b │  1 │  2  │
└───────┴────┴─────┘
after
";
        assert_eq!(s, expect);
        // narrow terminal: cells wrap instead of overflowing
        WIDTH.store(30, Ordering::Relaxed);
        let t = render_table(&["| a | b |".into(), "|---|---|".into(), "| one two three four five six | x |".into()]);
        WIDTH.store(0, Ordering::Relaxed);
        assert!(t.lines().all(|l| l.chars().count() <= 30), "{t}");
        assert!(t.contains("one two"), "{t}");
        // a lone pipe line isn't a table
        assert_eq!(render_table(&["| just text".into()]), "| just text\n");
    }
}

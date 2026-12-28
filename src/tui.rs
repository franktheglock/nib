//! Full-screen terminal UI: scrollable transcript, multi-line input with history and
//! completion, pickers, inline permission prompts and a status bar.

use crate::agent::{Ev, Level, Mode, Status, COMMANDS, EFFORTS};
use crate::paste::{self, Clip};
use crate::scratch;
use crate::host::{self, In, Reply, UiReq};
use serde_json::{json, Value};
use crate::term::{self, Md};
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event, KeyCode, KeyEvent,
    KeyEventKind, KeyModifiers, KeyboardEnhancementFlags, MouseButton, MouseEvent, MouseEventKind, PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{self as ct, EnterAlternateScreen, LeaveAlternateScreen};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use ratatui::{Frame, Terminal};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU8, Ordering};
use std::collections::VecDeque;
use std::sync::mpsc::{Receiver, Sender, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, Instant};
use unicode_width::UnicodeWidthChar;

/// Whether nib names the terminal tab (config `terminal_title`, default on).
pub static TITLE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// Set the terminal window/tab title (OSC 0).
fn write_title(t: &str) {
    use std::io::Write;
    let t: String = t.chars().filter(|c| !c.is_control()).collect();
    let mut o = std::io::stdout();
    let _ = write!(o, "\x1b]0;{t}\x07");
    let _ = o.flush();
}

/// A short topic for the tab title from the first message: its first line, cut at a word.
fn topic_of(msg: &str) -> String {
    let line = msg.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("");
    let line: String = line.split_whitespace().filter(|w| !w.starts_with('@')).collect::<Vec<_>>().join(" ");
    if line.chars().count() <= 40 {
        return line;
    }
    let mut out = String::new();
    for w in line.split(' ') {
        if out.chars().count() + w.chars().count() + 1 > 40 {
            break;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(w);
    }
    if out.is_empty() {
        out = line.chars().take(40).collect();
    }
    format!("{out}…")
}

/// Text kept in the on-screen transcript (~3 MB, thousands of screens of scrollback).
const TRANSCRIPT_BYTES: usize = 3_000_000;

const SPIN: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

// ---------------------------------------------------------------- transcript entries

#[derive(PartialEq)]
enum Kind {
    User,
    Assistant,
    Thinking,
    Tool,
    Note(Level),
    Turn,
    /// A run of tool calls folded into one line; `children` holds them.
    Group,
    /// Output from an extension (ANSI text, shown as is).
    Custom,
}

struct Entry {
    kind: Kind,
    text: String,
    preview: String,
    result: Option<(String, bool)>,
    /// Tail of a running command's output.
    live: String,
    children: Vec<Entry>,
    expanded: bool,
    open: bool,
    ver: u64,
    cache: Option<(u16, u64, Vec<Line<'static>>)>,
    /// Rendered height, kept after the lines themselves are dropped.
    height: Option<(u16, u64, usize)>,
    /// How an extension draws this tool call and its result, replacing the defaults.
    disp_call: Option<String>,
    disp_result: Option<String>,
    /// A tool call still streaming in (its call id); replaced by the real entry.
    draft: Option<String>,
}

impl Entry {
    /// A tool call whose preview is cut short until it's clicked open.
    fn expandable(&self) -> bool {
        self.kind == Kind::Tool && self.draft.is_none() && self.disp_call.is_none() && self.preview.trim_end().lines().count() > term::PREVIEW_LINES + 1
    }

    fn new(kind: Kind, text: String) -> Entry {
        Entry {
            kind,
            text,
            preview: String::new(),
            result: None,
            live: String::new(),
            children: vec![],
            expanded: false,
            open: false,
            ver: 0,
            cache: None,
            height: None,
            disp_call: None,
            disp_result: None,
            draft: None,
        }
    }

    fn ansi(&self) -> String {
        use term::{blue, bold, cyan, dim, green, italic, red, reset, yellow};
        match &self.kind {
            Kind::User => {
                let mut s = format!("{}{}›{} ", bold(), cyan(), reset());
                for (i, l) in self.text.lines().enumerate() {
                    if i > 0 {
                        s.push_str("\n  ");
                    }
                    s.push_str(&format!("{}{l}{}", bold(), reset()));
                }
                s
            }
            Kind::Assistant => {
                let mut md = Md::new();
                let mut s = md.feed(&self.text);
                s.push_str(&md.finish());
                s.trim_end_matches('\n').to_string()
            }
            Kind::Thinking => format!("{}{}✻ {}{}", dim(), italic(), self.text.trim().replace('\n', "\n  "), reset()),
            Kind::Tool => {
                let bullet = match &self.result {
                    None => yellow(),
                    Some((_, true)) => red(),
                    Some(_) => green(),
                };
                let _ = blue;
                let mut s = match &self.disp_call {
                    Some(c) => format!("{bullet}●{} {}", reset(), c.replace('\n', "\n  ")),
                    None => {
                        let mut s = format!("{bullet}●{} {}{}{}", reset(), bold(), self.header_text(), reset());
                        let pv = self.preview.trim_end();
                        if !pv.is_empty() {
                            s.push('\n');
                            if self.expanded || self.draft.is_some() {
                                s.push_str(pv);
                                if self.expandable() {
                                    s.push_str(&format!("\n{}      ▴ click to collapse{}", dim(), reset()));
                                }
                            } else {
                                s.push_str(&term::clip_preview(pv, "  (click to expand)"));
                            }
                        }
                        s
                    }
                };
                if let Some((r, err)) = &self.result {
                    let custom = self.disp_result.is_some();
                    let r = self.disp_result.as_ref().unwrap_or(r);
                    let color = if custom { "" } else if *err { red() } else { dim() };
                    for (i, l) in r.lines().enumerate() {
                        s.push_str(&format!("\n{color}{}{l}{}", if i == 0 { "  ⎿ " } else { "    " }, reset()));
                    }
                } else {
                    for l in self.live.lines() {
                        s.push_str(&format!("\n{}  │ {l}{}", dim(), reset()));
                    }
                }
                s
            }
            Kind::Group => {
                let failed = self.children.iter().filter(|c| matches!(c.result, Some((_, true)))).count();
                let arrow = if self.expanded { "▾" } else { "▸" };
                let mut s = format!("{}{arrow} {}{}", dim(), self.text, reset());
                if failed > 0 {
                    s.push_str(&format!("{} · {failed} failed{}", red(), reset()));
                }
                s.push_str(&format!("{}  (click or ctrl+o){}", dim(), reset()));
                if self.expanded {
                    for c in &self.children {
                        if c.kind == Kind::Thinking && c.text.trim().is_empty() {
                            continue;
                        }
                        s.push('\n');
                        s.push_str(&c.ansi());
                    }
                }
                s
            }
            Kind::Note(level) => {
                let color = match level {
                    Level::Dim => dim(),
                    Level::Info => "",
                    Level::Warn => yellow(),
                    Level::Error => red(),
                };
                format!("{color}{}{}", self.text, reset())
            }
            Kind::Turn => format!("{}  {}{}", dim(), self.text, reset()),
            Kind::Custom => format!("{}{}", self.text, reset()),
        }
    }

    fn header_text(&self) -> &str {
        &self.text
    }

    fn lines(&mut self, width: u16, first: bool) -> &Vec<Line<'static>> {
        let stale = match &self.cache {
            Some((w, v, _)) => *w != width || *v != self.ver,
            None => true,
        };
        if stale {
            let mut out = vec![];
            if !first && self.kind != Kind::Turn {
                out.push(Line::default());
            }
            for l in parse_ansi(&self.ansi()) {
                out.extend(wrap(&l, width as usize));
            }
            self.height = Some((width, self.ver, out.len()));
            self.cache = Some((width, self.ver, out));
        }
        &self.cache.as_ref().unwrap().2
    }

    /// Height in rows; renders only if it isn't known for this width and version.
    fn rows(&mut self, width: u16, first: bool) -> usize {
        match self.height {
            Some((w, v, n)) if w == width && v == self.ver => n,
            _ => self.lines(width, first).len(),
        }
    }

    fn bytes(&self) -> usize {
        self.text.len()
            + self.preview.len()
            + self.result.as_ref().map(|r| r.0.len()).unwrap_or(0)
            + self.children.iter().map(Entry::bytes).sum::<usize>()
    }

    /// "5 tool calls: bash ×3, edit_file ×2" for a group header.
    fn group_label(children: &[Entry]) -> String {
        let mut counts: Vec<(String, usize)> = vec![];
        for c in children.iter().filter(|c| c.kind == Kind::Tool) {
            let name = c.text.split(['(', ' ']).next().unwrap_or("").to_string();
            let name = if name == "$" { "shell".to_string() } else { name };
            match counts.iter_mut().find(|(n, _)| *n == name) {
                Some(e) => e.1 += 1,
                None => counts.push((name, 1)),
            }
        }
        let n: usize = counts.iter().map(|c| c.1).sum();
        let parts: Vec<String> = counts.iter().map(|(name, k)| if *k > 1 { format!("{name} ×{k}") } else { name.clone() }).collect();
        format!("{n} tool calls: {}", parts.join(", "))
    }
}

// ---------------------------------------------------------------- ANSI → styled, wrapped lines

type Cell = (char, Style);

/// A theme color by semantic name.
fn tc(key: &str) -> Color {
    crate::theme::color(key)
}

fn sel_style() -> Style {
    Style::default().fg(tc("selected_fg")).bg(tc("selected_bg"))
}

/// Basic ANSI color n (0–7) mapped onto the theme.
fn ansi_color(n: u16, bright: bool) -> Color {
    match n {
        0 => if bright { tc("dim") } else { Color::Black },
        1 => tc("error"),
        2 => tc("success"),
        3 => tc("warning"),
        4 => tc("info"),
        5 => tc("special"),
        6 => tc("accent"),
        _ => if bright { Color::White } else { Color::Gray },
    }
}

fn base_style() -> Style {
    match tc("text") {
        Color::Reset => Style::default(),
        c => Style::default().fg(c),
    }
}

fn parse_ansi(s: &str) -> Vec<Vec<Cell>> {
    let base = base_style();
    let mut lines = vec![vec![]];
    let mut st = base;
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            '\x1b' if it.peek() == Some(&']') => {
                // OSC (titles, hyperlinks): skip to BEL or ST
                while let Some(d) = it.next() {
                    if d == '\x07' || (d == '\x1b' && it.peek() == Some(&'\\')) {
                        if d == '\x1b' {
                            it.next();
                        }
                        break;
                    }
                }
            }
            '\x1b' if it.peek() == Some(&'[') => {
                it.next();
                let mut code = String::new();
                let mut fin = ' ';
                for d in it.by_ref() {
                    if d.is_ascii_alphabetic() || d == '~' {
                        fin = d;
                        break;
                    }
                    code.push(d);
                }
                if fin != 'm' {
                    continue;
                }
                let parts: Vec<u16> = code.split(';').map(|p| p.parse().unwrap_or(0)).collect();
                let mut i = 0;
                while i < parts.len() {
                    let n = parts[i];
                    st = match n {
                        0 => base,
                        1 => st.add_modifier(Modifier::BOLD),
                        2 => st.add_modifier(Modifier::DIM),
                        3 => st.add_modifier(Modifier::ITALIC),
                        4 => st.add_modifier(Modifier::UNDERLINED),
                        7 => st.add_modifier(Modifier::REVERSED),
                        9 => st.add_modifier(Modifier::CROSSED_OUT),
                        22 => st.remove_modifier(Modifier::BOLD | Modifier::DIM),
                        23 => st.remove_modifier(Modifier::ITALIC),
                        24 => st.remove_modifier(Modifier::UNDERLINED),
                        27 => st.remove_modifier(Modifier::REVERSED),
                        29 => st.remove_modifier(Modifier::CROSSED_OUT),
                        30..=37 => st.fg(ansi_color(n - 30, false)),
                        90..=97 => st.fg(ansi_color(n - 90, true)),
                        40..=47 => st.bg(ansi_color(n - 40, false)),
                        100..=107 => st.bg(ansi_color(n - 100, true)),
                        39 => Style { fg: base.fg, ..st },
                        49 => Style { bg: None, ..st },
                        38 | 48 => {
                            let col = match parts.get(i + 1) {
                                Some(5) => {
                                    i += 2;
                                    parts.get(i).map(|&x| Color::Indexed(x as u8))
                                }
                                Some(2) => {
                                    i += 4;
                                    match (parts.get(i - 2), parts.get(i - 1), parts.get(i)) {
                                        (Some(&r), Some(&g), Some(&b)) => Some(Color::Rgb(r as u8, g as u8, b as u8)),
                                        _ => None,
                                    }
                                }
                                _ => None,
                            };
                            match col {
                                Some(c) if n == 38 => st.fg(c),
                                Some(c) => st.bg(c),
                                None => st,
                            }
                        }
                        _ => st,
                    };
                    i += 1;
                }
            }
            '\n' => lines.push(vec![]),
            '\r' => {}
            '\t' => lines.last_mut().unwrap().extend(std::iter::repeat_n((' ', st), 4)),
            c if c.is_control() => {}
            c => lines.last_mut().unwrap().push((c, st)),
        }
    }
    lines
}

/// ANSI text lines as styled lines cut to `width` (no wrapping: components lay out their own).
fn ansi_lines(src: &[String], width: u16) -> Vec<Line<'static>> {
    src.iter()
        .map(|l| {
            let mut cells = parse_ansi(l).into_iter().next().unwrap_or_default();
            let mut w = 0;
            let keep = cells.iter().take_while(|(c, _)| {
                w += c.width().unwrap_or(0);
                w <= width as usize
            }).count();
            cells.truncate(keep);
            to_line(&cells)
        })
        .collect()
}

fn to_line(cells: &[Cell]) -> Line<'static> {
    let mut spans: Vec<Span<'static>> = vec![];
    let mut cur = String::new();
    let mut cur_st = Style::default();
    for (c, st) in cells {
        if *st != cur_st && !cur.is_empty() {
            spans.push(Span::styled(std::mem::take(&mut cur), cur_st));
        }
        cur_st = *st;
        cur.push(*c);
    }
    if !cur.is_empty() {
        spans.push(Span::styled(cur, cur_st));
    }
    Line::from(spans)
}

/// Word-wrap a styled line to `width` columns.
fn wrap(line: &[Cell], width: usize) -> Vec<Line<'static>> {
    let width = width.max(4);
    let mut out = vec![];
    let mut cur: Vec<Cell> = vec![];
    let mut cur_w = 0;
    for &(c, st) in line {
        let w = c.width().unwrap_or(0);
        if cur_w + w > width && !cur.is_empty() {
            let brk = cur.iter().rposition(|(ch, _)| *ch == ' ').filter(|&i| i > 0);
            match brk {
                Some(i) => {
                    let rest = cur.split_off(i + 1);
                    cur.pop();
                    out.push(to_line(&cur));
                    cur = rest;
                }
                None => {
                    out.push(to_line(&cur));
                    cur.clear();
                }
            }
            cur_w = cur.iter().map(|(ch, _)| ch.width().unwrap_or(0)).sum();
        }
        cur.push((c, st));
        cur_w += w;
    }
    out.push(to_line(&cur));
    out
}

// ---------------------------------------------------------------- input line editor

#[derive(Default)]
struct Input {
    buf: String,
    cur: usize,
}

impl Input {
    fn insert(&mut self, s: &str) {
        self.buf.insert_str(self.cur, s);
        self.cur += s.len();
    }
    fn prev(&self) -> usize {
        self.buf[..self.cur].char_indices().last().map(|(i, _)| i).unwrap_or(0)
    }
    fn next(&self) -> usize {
        self.buf[self.cur..].chars().next().map(|c| self.cur + c.len_utf8()).unwrap_or(self.cur)
    }
    fn backspace(&mut self) {
        if self.cur > 0 {
            let p = self.prev();
            self.buf.replace_range(p..self.cur, "");
            self.cur = p;
        }
    }
    fn delete(&mut self) {
        let n = self.next();
        self.buf.replace_range(self.cur..n, "");
    }
    fn line_start(&self) -> usize {
        self.buf[..self.cur].rfind('\n').map(|i| i + 1).unwrap_or(0)
    }
    fn line_end(&self) -> usize {
        self.buf[self.cur..].find('\n').map(|i| self.cur + i).unwrap_or(self.buf.len())
    }
    fn delete_word(&mut self) {
        let before = &self.buf[..self.cur];
        let trimmed = before.trim_end();
        let start = trimmed.rfind(|c: char| c.is_whitespace() || c == '/').map(|i| i + 1).unwrap_or(0);
        self.buf.replace_range(start..self.cur, "");
        self.cur = start;
    }
    fn col_offset(&self, start: usize, end: usize, col: usize) -> usize {
        self.buf[start..end].char_indices().nth(col).map(|(i, _)| start + i).unwrap_or(end)
    }
    /// Move up a line; false if already on the first line.
    fn up(&mut self) -> bool {
        let ls = self.line_start();
        if ls == 0 {
            return false;
        }
        let col = self.buf[ls..self.cur].chars().count();
        let prev_end = ls - 1;
        let prev_start = self.buf[..prev_end].rfind('\n').map(|i| i + 1).unwrap_or(0);
        self.cur = self.col_offset(prev_start, prev_end, col);
        true
    }
    fn down(&mut self) -> bool {
        let le = self.line_end();
        if le == self.buf.len() {
            return false;
        }
        let col = self.buf[self.line_start()..self.cur].chars().count();
        let next_start = le + 1;
        let next_end = self.buf[next_start..].find('\n').map(|i| next_start + i).unwrap_or(self.buf.len());
        self.cur = self.col_offset(next_start, next_end, col);
        true
    }
    fn set(&mut self, s: String) {
        self.cur = s.len();
        self.buf = s;
    }
    fn take(&mut self) -> String {
        self.cur = 0;
        std::mem::take(&mut self.buf)
    }
}

// ---------------------------------------------------------------- app state

struct Picker {
    title: String,
    items: Vec<(String, String)>,
    filter: String,
    sel: usize,
}

impl Picker {
    fn visible(&self) -> Vec<usize> {
        let f = self.filter.to_lowercase();
        let words: Vec<&str> = f.split_whitespace().collect();
        (0..self.items.len()).filter(|&i| words.iter().all(|w| self.items[i].0.to_lowercase().contains(w))).collect()
    }
}

/// Information shown over the transcript until Esc (/cost, /help, …).
struct Panel {
    title: String,
    text: String,
    scroll: usize,
}

/// Lines an extension keeps above or below the input.
struct Widget {
    ext: String,
    key: String,
    lines: Vec<String>,
    below: bool,
}

enum DKind {
    Select { opts: Vec<(String, Value, String)>, sel: usize, filter: String },
    Confirm { message: String, yes: bool },
    Text { placeholder: String, secret: bool, multiline: bool, buf: Input },
}

/// A dialog an extension opened; answered through `reply`.
struct Dialog {
    ext: String,
    title: String,
    kind: DKind,
    reply: Reply,
    deadline: Option<Instant>,
}

impl Dialog {
    fn cancel(self) {
        match self.kind {
            DKind::Confirm { .. } => self.reply.ok(json!(false)),
            _ => self.reply.ok(Value::Null),
        }
    }
}

fn select_visible(opts: &[(String, Value, String)], filter: &str) -> Vec<usize> {
    let f = filter.to_lowercase();
    (0..opts.len()).filter(|&i| f.split_whitespace().all(|w| opts[i].0.to_lowercase().contains(w) || opts[i].2.to_lowercase().contains(w))).collect()
}

/// An extension's own component, drawn from the lines it sends; it gets the keys.
struct Comp {
    ext: String,
    id: String,
    lines: Vec<String>,
    overlay: bool,
    anchor: String,
    width: Option<u16>,
    max_height: Option<u16>,
    margin: u16,
    reply: Reply,
}

/// A key as extensions name it ("ctrl+k", "enter", "a") plus the text it types.
fn key_name(k: &KeyEvent) -> (String, String) {
    let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
    let alt = k.modifiers.contains(KeyModifiers::ALT);
    let shift = k.modifiers.contains(KeyModifiers::SHIFT);
    let (name, text) = match k.code {
        KeyCode::Char(' ') => ("space".to_string(), " ".to_string()),
        KeyCode::Char(c) => {
            if !ctrl && !alt {
                return (c.to_string(), c.to_string());
            }
            (c.to_lowercase().to_string(), String::new())
        }
        KeyCode::Enter => ("enter".into(), String::new()),
        KeyCode::Esc => ("escape".into(), String::new()),
        KeyCode::Tab => ("tab".into(), String::new()),
        KeyCode::BackTab => return ("shift+tab".into(), String::new()),
        KeyCode::Backspace => ("backspace".into(), String::new()),
        KeyCode::Delete => ("delete".into(), String::new()),
        KeyCode::Insert => ("insert".into(), String::new()),
        KeyCode::Up => ("up".into(), String::new()),
        KeyCode::Down => ("down".into(), String::new()),
        KeyCode::Left => ("left".into(), String::new()),
        KeyCode::Right => ("right".into(), String::new()),
        KeyCode::Home => ("home".into(), String::new()),
        KeyCode::End => ("end".into(), String::new()),
        KeyCode::PageUp => ("pageup".into(), String::new()),
        KeyCode::PageDown => ("pagedown".into(), String::new()),
        KeyCode::F(n) => (format!("f{n}"), String::new()),
        _ => (String::new(), String::new()),
    };
    let mut parts = vec![];
    if ctrl {
        parts.push("ctrl");
    }
    if alt {
        parts.push("alt");
    }
    let shifted_char = matches!(k.code, KeyCode::Char(c) if c.is_uppercase());
    if shift && (!matches!(k.code, KeyCode::Char(_)) || shifted_char) {
        parts.push("shift");
    }
    parts.push(&name);
    (parts.join("+"), text)
}

/// Text in an editable buffer as wrapped lines plus the cursor's (row, col).
fn render_buf(input: &Input, width: u16, secret: bool, first: Span<'static>, cont: &str) -> (Vec<Line<'static>>, (usize, usize)) {
    let w = (width as usize).max(8);
    let indent = first.content.chars().map(|c| c.width().unwrap_or(0)).sum::<usize>();
    let cur_char = input.buf[..input.cur].chars().count();
    let mut lines: Vec<Vec<Span<'static>>> = vec![vec![first]];
    let mut row_text = String::new();
    let (mut row, mut col) = (0usize, indent);
    let mut cursor = (0, indent);
    let flush = |lines: &mut Vec<Vec<Span<'static>>>, t: &mut String| {
        if !t.is_empty() {
            lines.last_mut().unwrap().push(Span::raw(std::mem::take(t)));
        }
    };
    let cont_w = cont.chars().count();
    for (i, c) in input.buf.chars().enumerate() {
        if i == cur_char {
            cursor = (row, col);
        }
        if c == '\n' {
            flush(&mut lines, &mut row_text);
            lines.push(vec![Span::raw(cont.to_string())]);
            row += 1;
            col = cont_w;
            continue;
        }
        let shown = if secret { '•' } else { c };
        let cw = shown.width().unwrap_or(0);
        if col + cw > w {
            flush(&mut lines, &mut row_text);
            lines.push(vec![Span::raw(cont.to_string())]);
            row += 1;
            col = cont_w;
            if i == cur_char {
                cursor = (row, col);
            }
        }
        row_text.push(shown);
        col += cw;
    }
    flush(&mut lines, &mut row_text);
    if cur_char >= input.buf.chars().count() {
        cursor = if col >= w { (row + 1, cont_w) } else { (row, col) };
        if col >= w {
            lines.push(vec![Span::raw(cont.to_string())]);
        }
    }
    (lines.into_iter().map(Line::from).collect(), cursor)
}

struct Completion {
    start: usize,
    replacement: String,
    label: String,
    desc: String,
    is_cmd: bool,
    is_dir: bool,
    /// Shown for a command whose arguments are being typed: display only, takes no keys.
    hint: bool,
}

struct App {
    entries: Vec<Entry>,
    input: Input,
    stash: Option<String>,
    history: Vec<String>,
    hist_pos: Option<usize>,
    hist_draft: String,
    scroll: usize,
    last_total: usize,
    /// Entries dropped from the top of the transcript to bound memory.
    trimmed: usize,
    view_h: usize,
    busy: Option<(String, Instant)>,
    status: Status,
    mode: Arc<AtomicU8>,
    effort: Arc<AtomicU8>,
    queued: usize,
    ask: Option<(String, Sender<Option<String>>)>,
    picker: Option<Picker>,
    prompt: Option<(String, bool, String)>,
    pop_sel: usize,
    pop_dismissed: bool,
    ctrl_c: bool,
    quit: bool,
    cmd_tx: Sender<In>,
    cwd: PathBuf,
    started: Instant,
    /// First transcript row shown and the transcript's width, for mapping mouse positions.
    view_start: usize,
    view_w: u16,
    sel: Option<Sel>,
    flash: Option<(String, Instant)>,
    /// Slash commands from extensions, for completion.
    ext_cmds: Vec<(String, String)>,
    /// Redraw every cell (something may have written to the terminal behind our back).
    repaint: bool,
    panel: Option<Panel>,
    /// The theme before a theme picker started previewing (restored if it's dismissed).
    theme_orig: Option<String>,
    /// Extension UI: status-bar texts (ext, key, text), widgets, header and footer.
    statuses: Vec<(String, String, String)>,
    widgets: Vec<Widget>,
    header: Option<(String, Vec<String>)>,
    footer: Option<(String, Vec<String>)>,
    working_msg: Option<String>,
    working_visible: bool,
    indicator: Option<(Vec<String>, u64)>,
    thinking_label: Option<String>,
    tools_expanded: bool,
    dialogs: VecDeque<Dialog>,
    comps: Vec<Comp>,
    /// Completions from an extension for the input as it was (start, value, label, description).
    ac: Option<(String, Vec<(usize, String, String, String)>)>,
    ac_wait: Option<(String, Receiver<Result<Value, String>>)>,
    /// Top row of the transcript on screen (a header can push it down).
    view_y: u16,
    /// What the conversation is about, for the terminal tab title.
    topic: Option<String>,
    /// Where the next Tool entry goes: the slot of its streamed draft.
    replace_at: Option<usize>,
    ext_title: Option<(String, String)>,
    /// What the user might type next, shown in the empty input until they send something.
    suggestion: Option<String>,
    shown_title: String,
    /// The system clipboard being read, and files sent through the paste page.
    clip_wait: Option<Receiver<Result<Option<Clip>, String>>>,
    uploads: (Sender<String>, Receiver<String>),
    page: Option<paste::Page>,
    /// Whether the terminal can hand over its clipboard (asked on the first paste).
    osc_clip: Option<bool>,
    /// Read the terminal's clipboard after the next draw (it blocks until it has arrived).
    osc_due: bool,
}

/// A mouse selection in transcript (row, display column) coordinates; rows count from the top.
#[derive(Clone, Copy)]
struct Sel {
    anchor: (usize, usize),
    head: (usize, usize),
}

impl Sel {
    fn ordered(&self) -> ((usize, usize), (usize, usize)) {
        if self.anchor <= self.head { (self.anchor, self.head) } else { (self.head, self.anchor) }
    }
    /// Display columns [from, to) selected on `row`.
    fn cols(&self, row: usize) -> Option<(usize, usize)> {
        let (a, b) = self.ordered();
        if row < a.0 || row > b.0 {
            return None;
        }
        let from = if row == a.0 { a.1 } else { 0 };
        let to = if row == b.0 { b.1 + 1 } else { usize::MAX };
        Some((from, to))
    }
}

/// Copy to the system clipboard with OSC 52 (works over SSH in Windows Terminal, iTerm2,
/// kitty, WezTerm, Ghostty, foot, Alacritty, and tmux with set-clipboard on).
fn osc52(text: &str) {
    use std::io::Write;
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let b = text.as_bytes();
    let mut out = String::with_capacity(b.len() * 4 / 3 + 16);
    out.push_str("\x1b]52;c;");
    for c in b.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            if i <= c.len() {
                out.push(T[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out.push('\x07');
    let mut so = std::io::stdout();
    let _ = so.write_all(out.as_bytes());
    let _ = so.flush();
}

fn history_path() -> PathBuf {
    crate::config::data_dir().join("history.json")
}

impl App {
    fn push(&mut self, e: Entry) {
        self.close_open();
        self.entries.push(e);
        self.trim();
    }

    /// Keep the on-screen transcript under TRANSCRIPT_BYTES by dropping the oldest entries.
    /// (The conversation sent to the model is separate and unaffected.)
    fn trim(&mut self) {
        let mut total: usize = self.entries.iter().map(Entry::bytes).sum();
        if total <= TRANSCRIPT_BYTES {
            return;
        }
        if self.trimmed > 0 {
            total -= self.entries.remove(0).bytes(); // the old "trimmed" note
        }
        let mut n = 0;
        while total > TRANSCRIPT_BYTES * 3 / 4 && self.entries.len() > 2 {
            total -= self.entries[n].bytes();
            n += 1;
            if n >= self.entries.len() - 2 {
                break;
            }
        }
        self.entries.drain(..n);
        self.trimmed += n;
        let note = format!("⋯ {} earlier entries scrolled out of memory (the conversation itself is kept)", self.trimmed);
        self.entries.insert(0, Entry::new(Kind::Note(Level::Dim), note));
        self.last_total = 0;
    }

    /// Fold the finished run of tool calls (and the thinking between them) at the end of the
    /// transcript into one collapsed line, once the model moves on to its answer.
    fn fold_tools(&mut self) {
        let mut start = self.entries.len();
        while start > 0 && matches!(self.entries[start - 1].kind, Kind::Tool | Kind::Thinking) {
            start -= 1;
        }
        let run = &self.entries[start..];
        let tools = run.iter().filter(|e| e.kind == Kind::Tool).count();
        if tools < 2 || run.iter().any(|e| e.kind == Kind::Tool && e.result.is_none()) {
            return;
        }
        let mut children: Vec<Entry> = self.entries.drain(start..).collect();
        for c in &mut children {
            c.cache = None;
            c.open = false;
        }
        let mut g = Entry::new(Kind::Group, Entry::group_label(&children));
        g.children = children;
        g.expanded = self.tools_expanded;
        self.entries.push(g);
    }

    /// The entry shown on transcript row `row`, and the row within it.
    fn entry_at(&mut self, row: usize) -> Option<(usize, usize)> {
        let w = self.view_w;
        let mut off = 0;
        for (i, e) in self.entries.iter_mut().enumerate() {
            let n = e.rows(w, i == 0);
            if row < off + n {
                return Some((i, row - off));
            }
            off += n;
        }
        None
    }

    fn close_open(&mut self) {
        if let Some(last) = self.entries.last_mut() {
            if last.open {
                last.open = false;
            }
        }
    }

    fn stream(&mut self, kind: Kind, s: String) {
        if let Some(last) = self.entries.last_mut() {
            if last.open && last.kind == kind {
                last.text.push_str(&s);
                last.ver += 1;
                return;
            }
        }
        if kind == Kind::Assistant {
            self.fold_tools();
        }
        let mut e = Entry::new(kind, s);
        e.open = true;
        self.push(e);
        self.entries.last_mut().unwrap().open = true;
    }

    fn on_event(&mut self, ev: Ev) {
        match ev {
            Ev::Text(s) => self.stream(Kind::Assistant, s),
            Ev::Thinking(s) => self.stream(Kind::Thinking, s),
            Ev::BlockEnd => self.close_open(),
            Ev::Busy(l) => {
                self.busy = match (l, self.busy.take()) {
                    (Some(l), Some((_, t))) => Some((l, t)),
                    (Some(l), None) => Some((l, Instant::now())),
                    (None, _) => None,
                };
            }
            Ev::Tool { header, preview } => {
                let mut e = Entry::new(Kind::Tool, header);
                e.preview = preview;
                // in place of its live draft, so calls keep their order
                match self.replace_at.take().filter(|&i| i < self.entries.len() && self.entries[i].draft.is_some()) {
                    Some(i) => self.entries[i] = e,
                    None => self.push(e),
                }
            }
            Ev::ToolDraft { id, header, body } => {
                match self.entries.iter_mut().rev().take(50).find(|e| e.draft.as_deref() == Some(id.as_str())) {
                    Some(e) => {
                        e.text = header;
                        e.preview = body;
                        e.ver += 1;
                    }
                    None => {
                        let mut e = Entry::new(Kind::Tool, header);
                        e.preview = body;
                        e.draft = Some(id);
                        self.push(e);
                    }
                }
            }
            Ev::DraftDone(id) => {
                self.replace_at = self.entries.iter().rposition(|e| e.draft.as_deref() == Some(id.as_str()));
            }
            Ev::ToolDone { summary, error } => {
                if let Some(e) = self.entries.iter_mut().rev().find(|e| e.kind == Kind::Tool && e.result.is_none() && e.draft.is_none()) {
                    e.result = Some((summary, error));
                    e.live = String::new();
                    e.ver += 1;
                }
            }
            Ev::Commands(c) => self.ext_cmds = c,
            Ev::ToolOutput(t) => {
                if let Some(e) = self.entries.iter_mut().rev().find(|e| e.kind == Kind::Tool && e.result.is_none() && e.draft.is_none()) {
                    e.live = t;
                    e.ver += 1;
                }
            }
            Ev::Note(level, s) => self.push(Entry::new(Kind::Note(level), s)),
            Ev::User(s) => {
                if self.topic.is_none() && !s.starts_with('/') {
                    self.topic = Some(topic_of(&s)).filter(|t| !t.is_empty());
                }
                self.queued = self.queued.saturating_sub(1);
                self.push(Entry::new(Kind::User, s));
                self.scroll = 0;
            }
            Ev::Status(s) => self.status = s,
            Ev::Ask { always, reply } => {
                if !self.input.buf.is_empty() {
                    self.stash = Some(self.input.take());
                }
                self.ask = Some((always, reply));
                self.scroll = 0;
            }
            Ev::Pick { title, items } => self.picker = Some(Picker { title, items, filter: String::new(), sel: 0 }),
            Ev::Input { title, secret, prefix } => {
                if !self.input.buf.is_empty() {
                    self.stash = Some(self.input.take());
                }
                self.prompt = Some((title, secret, prefix));
            }
            Ev::Suggest(s) => self.suggestion = s,
            Ev::Clear => {
                self.suggestion = None;
                self.topic = None;
                self.entries.clear();
                self.trimmed = 0;
                self.scroll = 0;
                self.last_total = 0;
            }
            Ev::TurnEnd(s) => {
                // drafts of calls that never ran (cut off, or the request failed)
                self.entries.retain(|e| e.draft.is_none());
                self.replace_at = None;
                self.fold_tools();
                self.push(Entry::new(Kind::Turn, s));
            }
            Ev::Ui(r) => self.on_ui(r),
            Ev::ExtGone(name) => self.ext_gone(&name),
            Ev::ToolDisplay { call, result } => {
                if let Some(e) = self.entries.iter_mut().rev().find(|e| e.kind == Kind::Tool && e.draft.is_none()) {
                    if call.is_some() {
                        e.disp_call = call;
                    }
                    if result.is_some() {
                        e.disp_result = result;
                    }
                    e.ver += 1;
                }
            }
            Ev::Panel { title, text } => self.panel = Some(Panel { title, text, scroll: 0 }),
            Ev::Theme => self.retheme(),
            Ev::ThemePick { title, items } => {
                let cur = crate::theme::current().name;
                let sel = items.iter().position(|(_, v)| v.strip_prefix("/theme ") == Some(cur.as_str())).unwrap_or(0);
                self.theme_orig = Some(cur);
                self.picker = Some(Picker { title, items, filter: String::new(), sel });
            }
            Ev::Custom(s) => self.push(Entry::new(Kind::Custom, s)),
        }
    }

    fn set_expanded(&mut self, expand: bool) {
        self.tools_expanded = expand;
        for e in self.entries.iter_mut().filter(|e| e.kind == Kind::Group) {
            e.expanded = expand;
            e.ver += 1;
        }
    }

    /// Re-render everything in the new theme's colors.
    fn retheme(&mut self) {
        for e in &mut self.entries {
            e.ver += 1;
            for c in &mut e.children {
                c.ver += 1;
                c.cache = None;
            }
        }
        self.repaint = true;
    }

    /// Apply the theme under the picker's selection (a live preview).
    fn preview_theme(&mut self) {
        let Some(p) = &self.picker else { return };
        let vis = p.visible();
        let Some(&i) = vis.get(p.sel) else { return };
        let target = match p.items[i].1.strip_prefix("/theme ") {
            Some(n) if n != "create" => n.to_string(),
            _ => self.theme_orig.clone().unwrap_or_default(),
        };
        if !target.is_empty() && crate::theme::current().name != target && crate::theme::set(&target).is_ok() {
            self.retheme();
        }
    }

    fn end_theme_preview(&mut self, chosen: Option<&str>) {
        if let Some(orig) = self.theme_orig.take() {
            let keeps = chosen.and_then(|c| c.strip_prefix("/theme ")).is_some_and(|n| n != "create");
            if !keeps && crate::theme::current().name != orig {
                let _ = crate::theme::set(&orig);
                self.retheme();
            }
        }
    }

    /// The tab title: an extension's, or "nib · topic" with a spinner while working.
    fn update_title(&mut self) {
        if !TITLE.load(Ordering::Relaxed) && self.ext_title.is_none() {
            return;
        }
        let t = match (&self.ext_title, &self.topic) {
            (Some((_, t)), _) => t.clone(),
            (None, topic) => {
                let name = match topic {
                    Some(t) => format!("nib · {t}"),
                    None => "nib".to_string(),
                };
                if self.busy.is_some() {
                    let frame = SPIN[(self.started.elapsed().as_millis() / 250) as usize % SPIN.len()];
                    format!("{frame} {name}")
                } else if self.ask.is_some() || !self.dialogs.is_empty() {
                    format!("? {name}") // waiting for you
                } else {
                    name
                }
            }
        };
        if t != self.shown_title {
            write_title(&t);
            self.shown_title = t;
        }
    }

    fn ext_gone(&mut self, name: &str) {
        if self.ext_title.as_ref().is_some_and(|t| t.0 == name) {
            self.ext_title = None;
        }
        self.statuses.retain(|s| s.0 != name);
        self.widgets.retain(|w| w.ext != name);
        if self.header.as_ref().is_some_and(|h| h.0 == name) {
            self.header = None;
        }
        if self.footer.as_ref().is_some_and(|h| h.0 == name) {
            self.footer = None;
        }
        self.comps.retain(|c| c.ext != name);
        self.dialogs.retain(|d| d.ext != name);
    }

    /// A UI request from an extension.
    fn on_ui(&mut self, r: UiReq) {
        let p = &r.params;
        let s = |k: &str| p[k].as_str().unwrap_or("").to_string();
        let deadline = p["timeout_ms"].as_u64().filter(|&ms| ms > 0).map(|ms| Instant::now() + Duration::from_millis(ms));
        match r.method.as_str() {
            "notify" => {
                let level = match p["level"].as_str() {
                    Some("error") => Level::Error,
                    Some("warning" | "warn") => Level::Warn,
                    _ => Level::Info,
                };
                self.push(Entry::new(Kind::Note(level), s("message")));
            }
            "set_status" => {
                let key = s("key");
                self.statuses.retain(|(e, k, _)| !(*e == r.ext && *k == key));
                if let Some(t) = p["text"].as_str().filter(|t| !t.is_empty()) {
                    self.statuses.push((r.ext.clone(), key, t.to_string()));
                }
            }
            "set_widget" => {
                let key = s("key");
                self.widgets.retain(|w| !(w.ext == r.ext && w.key == key));
                if !p["lines"].is_null() {
                    let below = p["placement"].as_str() == Some("belowEditor");
                    self.widgets.push(Widget { ext: r.ext.clone(), key, lines: host::lines_of(&p["lines"]), below });
                }
            }
            "set_footer" => self.footer = (!p["lines"].is_null()).then(|| (r.ext.clone(), host::lines_of(&p["lines"]))),
            "set_header" => self.header = (!p["lines"].is_null()).then(|| (r.ext.clone(), host::lines_of(&p["lines"]))),
            // an extension's title wins over the automatic one; an empty title hands it back
            "set_title" => self.ext_title = p["title"].as_str().filter(|t| !t.is_empty()).map(|t| (r.ext.clone(), t.to_string())),
            "set_working_message" => self.working_msg = p["message"].as_str().filter(|m| !m.is_empty()).map(String::from),
            "set_working_visible" => self.working_visible = p["visible"].as_bool().unwrap_or(true),
            "set_working_indicator" => {
                self.indicator = p["frames"]
                    .as_array()
                    .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect::<Vec<_>>())
                    .filter(|f| !f.is_empty())
                    .map(|f| (f, p["interval_ms"].as_u64().unwrap_or(90).max(16)))
            }
            "set_hidden_thinking_label" => self.thinking_label = p["label"].as_str().filter(|m| !m.is_empty()).map(String::from),
            "get_editor_text" => r.reply.ok(json!(self.input.buf)),
            "set_editor_text" => {
                self.input.set(s("text"));
                if let Some(c) = p["cursor"].as_u64() {
                    self.input.cur = self.input.buf.char_indices().nth(c as usize).map(|(i, _)| i).unwrap_or(self.input.buf.len());
                }
            }
            "paste_to_editor" => self.paste(s("text")),
            "get_tools_expanded" => r.reply.ok(json!(self.tools_expanded)),
            "set_tools_expanded" => self.set_expanded(p["expanded"].as_bool().unwrap_or(false)),
            "select" => {
                let opts: Vec<(String, Value, String)> = p["options"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|o| match o {
                        Value::String(x) => (x.clone(), o.clone(), String::new()),
                        _ => (
                            o["label"].as_str().map(String::from).unwrap_or_else(|| o["value"].to_string()),
                            if o.get("value").is_some() { o["value"].clone() } else { o["label"].clone() },
                            o["description"].as_str().unwrap_or("").to_string(),
                        ),
                    })
                    .collect();
                if opts.is_empty() {
                    return r.reply.ok(Value::Null);
                }
                self.dialogs.push_back(Dialog { ext: r.ext.clone(), title: s("title"), kind: DKind::Select { opts, sel: 0, filter: String::new() }, reply: r.reply, deadline });
            }
            "confirm" => {
                self.dialogs.push_back(Dialog { ext: r.ext.clone(), title: s("title"), kind: DKind::Confirm { message: s("message"), yes: true }, reply: r.reply, deadline });
            }
            "input" | "editor" => {
                let multiline = r.method == "editor";
                let mut buf = Input::default();
                buf.set(s("text"));
                let kind = DKind::Text { placeholder: s("placeholder"), secret: p["secret"].as_bool().unwrap_or(false), multiline, buf };
                self.dialogs.push_back(Dialog { ext: r.ext.clone(), title: s("title"), kind, reply: r.reply, deadline });
            }
            "custom" => {
                let num = |k: &str| p[k].as_u64().map(|v| v.min(u16::MAX as u64) as u16);
                self.comps.push(Comp {
                    ext: r.ext.clone(),
                    id: s("id"),
                    lines: host::lines_of(&p["lines"]),
                    overlay: p["overlay"].as_bool().unwrap_or(false),
                    anchor: p["anchor"].as_str().unwrap_or("center").to_string(),
                    width: num("width"),
                    max_height: num("max_height"),
                    margin: num("margin").unwrap_or(1),
                    reply: r.reply,
                });
            }
            "custom_update" => {
                let id = s("id");
                if let Some(c) = self.comps.iter_mut().find(|c| c.ext == r.ext && c.id == id) {
                    c.lines = host::lines_of(&p["lines"]);
                }
            }
            "custom_done" => {
                let id = s("id");
                if let Some(i) = self.comps.iter().position(|c| c.ext == r.ext && c.id == id) {
                    let c = self.comps.remove(i);
                    c.reply.ok(p["value"].clone());
                }
            }
            "append_entry" => self.push(Entry::new(Kind::Custom, host::lines_of(&p["lines"]).join("\n"))),
            "list_themes" => r.reply.ok(json!(crate::theme::list().into_iter().map(|(n, d)| json!({"name": n, "description": d})).collect::<Vec<_>>())),
            "set_theme" => match crate::theme::set(&s("name")) {
                Ok(_) => {
                    crate::theme::save(&s("name"));
                    self.retheme();
                    host::get().theme_changed();
                    r.reply.ok(json!(true));
                }
                Err(e) => r.reply.err(e),
            },
            "get_theme" => r.reply.ok(crate::theme::current().to_json()),
            other => r.reply.err(format!("unknown ui method {other}")),
        }
    }

    /// Keys for the front dialog.
    fn dialog_key(&mut self, k: KeyEvent) {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let alt = k.modifiers.contains(KeyModifiers::ALT);
        if k.code == KeyCode::Esc || (ctrl && k.code == KeyCode::Char('c')) {
            if let Some(d) = self.dialogs.pop_front() {
                d.cancel();
            }
            return;
        }
        let Some(d) = self.dialogs.front_mut() else { return };
        let mut done: Option<Value> = None;
        match &mut d.kind {
            DKind::Select { opts, sel, filter } => {
                let n = select_visible(opts, filter).len();
                match k.code {
                    KeyCode::Up => *sel = sel.saturating_sub(1),
                    KeyCode::Down => *sel = (*sel + 1).min(n.saturating_sub(1)),
                    KeyCode::PageUp => *sel = sel.saturating_sub(10),
                    KeyCode::PageDown => *sel = (*sel + 10).min(n.saturating_sub(1)),
                    KeyCode::Enter => {
                        if let Some(&i) = select_visible(opts, filter).get(*sel) {
                            done = Some(opts[i].1.clone());
                        }
                    }
                    KeyCode::Backspace => {
                        filter.pop();
                        *sel = 0;
                    }
                    KeyCode::Char(c) if !ctrl => {
                        filter.push(c);
                        *sel = 0;
                    }
                    _ => {}
                }
            }
            DKind::Confirm { yes, .. } => match k.code {
                KeyCode::Char('y' | 'Y') => done = Some(json!(true)),
                KeyCode::Char('n' | 'N') => done = Some(json!(false)),
                KeyCode::Left | KeyCode::Right | KeyCode::Tab | KeyCode::BackTab => *yes = !*yes,
                KeyCode::Enter => done = Some(json!(*yes)),
                _ => {}
            },
            DKind::Text { multiline, buf, .. } => match k.code {
                KeyCode::Char('s') if ctrl && *multiline => done = Some(json!(buf.buf)),
                KeyCode::Enter if *multiline && !ctrl && !alt => buf.insert("\n"),
                KeyCode::Enter => done = Some(json!(buf.buf)),
                KeyCode::Backspace if alt || ctrl => buf.delete_word(),
                KeyCode::Char('w') if ctrl => buf.delete_word(),
                KeyCode::Char('u') if ctrl => {
                    let s = buf.line_start();
                    buf.buf.replace_range(s..buf.cur, "");
                    buf.cur = s;
                }
                KeyCode::Backspace => buf.backspace(),
                KeyCode::Delete => buf.delete(),
                KeyCode::Left => buf.cur = buf.prev(),
                KeyCode::Right => buf.cur = buf.next(),
                KeyCode::Home => buf.cur = buf.line_start(),
                KeyCode::End => buf.cur = buf.line_end(),
                KeyCode::Up => {
                    buf.up();
                }
                KeyCode::Down => {
                    buf.down();
                }
                KeyCode::Char(c) if !ctrl => {
                    let mut b = [0u8; 4];
                    buf.insert(c.encode_utf8(&mut b));
                }
                _ => {}
            },
        }
        if let Some(v) = done {
            if let Some(d) = self.dialogs.pop_front() {
                d.reply.ok(v);
            }
        }
    }

    /// Ask extensions for completions of the word being typed (the answer arrives later).
    fn ext_autocomplete(&mut self) {
        self.ac = None;
        self.ac_wait = None;
        let before = &self.input.buf[..self.input.cur];
        let word = before.rsplit(char::is_whitespace).next().unwrap_or("");
        if word.is_empty() || word.starts_with('@') || (before.starts_with('/') && !before.contains(char::is_whitespace)) {
            return;
        }
        let providers = host::get().reg.lock().unwrap().autocomplete.clone();
        for (ext, triggers) in providers {
            if triggers.is_empty() || triggers.iter().any(|t| word.starts_with(t.as_str())) {
                if let Some(rx) = host::get().autocomplete(&ext, &self.input.buf, before.chars().count()) {
                    self.ac_wait = Some((self.input.buf.clone(), rx));
                    return;
                }
            }
        }
    }

    /// Take an extension's completions if they arrived. True if the screen should change.
    fn poll_autocomplete(&mut self) -> bool {
        let Some((buf, rx)) = &self.ac_wait else { return false };
        let v = match rx.try_recv() {
            Ok(Ok(v)) => v,
            Err(TryRecvError::Empty) => return false,
            _ => {
                self.ac_wait = None;
                return false;
            }
        };
        let buf = buf.clone();
        self.ac_wait = None;
        if buf != self.input.buf {
            return false;
        }
        let before = &self.input.buf[..self.input.cur];
        let prefix = v["prefix"].as_str().unwrap_or("");
        let start = if !prefix.is_empty() && before.ends_with(prefix) {
            self.input.cur - prefix.len()
        } else {
            before.rfind(char::is_whitespace).map(|i| i + 1).unwrap_or(0)
        };
        let items: Vec<(usize, String, String, String)> = v["items"]
            .as_array()
            .into_iter()
            .flatten()
            .take(50)
            .filter_map(|x| {
                let val = x["value"].as_str()?.to_string();
                let label = x["label"].as_str().unwrap_or(&val).to_string();
                Some((start, val, label, x["description"].as_str().unwrap_or("").to_string()))
            })
            .collect();
        self.ac = (!items.is_empty()).then_some((buf, items));
        self.pop_sel = 0;
        true
    }

    fn answer(&mut self, a: Option<String>) {
        if let Some((_, reply)) = self.ask.take() {
            let _ = reply.send(a);
        }
        if let Some(s) = self.stash.take() {
            self.input.set(s);
        }
    }

    fn interrupt(&mut self) {
        crate::INTERRUPT.store(true, Ordering::Relaxed);
    }

    fn send(&mut self, line: String) {
        if self.busy.is_some() && !line.starts_with('/') && !line.starts_with('!') {
            self.queued += 1;
        }
        let _ = self.cmd_tx.send(In::Line(line));
    }

    fn submit(&mut self) {
        let text = self.input.take();
        self.hist_pos = None;
        if let Some((_, _, prefix)) = self.prompt.take() {
            if let Some(s) = self.stash.take() {
                self.input.set(s);
            }
            if !text.trim().is_empty() {
                self.send(format!("{prefix}{}", text.trim()));
            }
            return;
        }
        let t = text.trim().to_string();
        if t.is_empty() {
            return;
        }
        let secret = (t.starts_with("/login ") && t.split_whitespace().count() > 2) || (t.starts_with("/search key ") && t.split_whitespace().count() > 3);
        if !secret && self.history.last() != Some(&t) {
            self.history.push(t.clone());
        }
        self.scroll = 0;
        if t == "/exit" || t == "/quit" {
            self.quit = true;
            return;
        }
        if let Some(arg) = t.strip_prefix("/paste").filter(|a| a.is_empty() || a.starts_with(' ')) {
            match arg.trim() {
                "" => self.paste_clipboard(),
                "link" => self.paste_link(),
                _ => self.push(Entry::new(Kind::Note(Level::Error), "use /paste, or /paste link".into())),
            }
            return;
        }
        if self.busy.is_some() && !t.starts_with('/') {
            self.push(Entry::new(Kind::Note(Level::Dim), format!("queued for the agent's next step: {}", term::clip(&t, 80))));
        }
        self.send(t);
    }

    // ------------------------------------------------------------ completion

    fn completions(&self) -> Vec<Completion> {
        if self.prompt.is_some() || self.ask.is_some() || self.pop_dismissed {
            return vec![];
        }
        let before = &self.input.buf[..self.input.cur];
        let cmds = || COMMANDS.iter().map(|(c, d)| (*c, *d)).chain(self.ext_cmds.iter().map(|(c, d)| (c.as_str(), d.as_str())));
        if before.starts_with('/') && !before.contains(char::is_whitespace) {
            // a fully typed command stays listed (first, so it's selected): it still reads as a command
            let mut v: Vec<Completion> = cmds()
                .filter(|(c, _)| c.starts_with(before))
                .map(|(c, d)| Completion { start: 0, replacement: c.to_string(), label: c.to_string(), desc: d.to_string(), is_cmd: true, is_dir: false, hint: false })
                .collect();
            v.sort_by_key(|c| c.label != before);
            return v;
        }
        if let Some((word, _)) = self.input.buf.split_once(char::is_whitespace).filter(|(w, _)| w.starts_with('/') && !self.input.buf.contains('\n')) {
            if let Some((c, d)) = cmds().find(|(c, _)| *c == word) {
                return vec![Completion { start: 0, replacement: String::new(), label: c.to_string(), desc: d.to_string(), is_cmd: true, is_dir: false, hint: true }];
            }
        }
        if let Some((b, items)) = &self.ac {
            if *b == self.input.buf {
                return items
                    .iter()
                    .map(|(start, v, l, d)| Completion { start: *start, replacement: v.clone(), label: l.clone(), desc: d.clone(), is_cmd: false, is_dir: false, hint: false })
                    .collect();
            }
        }
        let start = before.rfind(char::is_whitespace).map(|i| i + 1).unwrap_or(0);
        let Some(path) = before[start..].strip_prefix('@') else { return vec![] };
        let (dir, prefix) = match path.rfind('/') {
            Some(i) => (&path[..=i], &path[i + 1..]),
            None => ("", path),
        };
        let base = crate::tools::resolve(&self.cwd, if dir.is_empty() { "." } else { dir });
        let Ok(rd) = std::fs::read_dir(base) else { return vec![] };
        let mut items: Vec<(bool, String)> = rd
            .flatten()
            .filter_map(|e| {
                let n = e.file_name().to_string_lossy().to_string();
                (n.starts_with(prefix) && (prefix.starts_with('.') || !n.starts_with('.'))).then(|| (e.path().is_dir(), n))
            })
            .collect();
        items.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        items
            .into_iter()
            .take(40)
            .map(|(is_dir, n)| {
                let rep = format!("@{dir}{n}{}", if is_dir { "/" } else { "" });
                Completion { start, label: rep.clone(), replacement: rep, desc: String::new(), is_cmd: false, is_dir, hint: false }
            })
            .collect()
    }

    fn accept(&mut self, c: &Completion) {
        let mut rep = c.replacement.clone();
        if !c.is_dir {
            rep.push(' ');
        }
        self.input.buf.replace_range(c.start..self.input.cur, &rep);
        self.input.cur = c.start + rep.len();
        self.pop_sel = 0;
    }

    // ------------------------------------------------------------ keys

    fn on_mouse(&mut self, m: MouseEvent) {
        if let Some(p) = self.panel.as_mut() {
            match m.kind {
                MouseEventKind::ScrollUp => p.scroll = p.scroll.saturating_sub(3),
                MouseEventKind::ScrollDown => p.scroll += 3,
                _ => {}
            }
            return;
        }
        let m = MouseEvent { row: m.row.saturating_sub(self.view_y), ..m };
        let row = |app: &Self| app.view_start + (m.row as usize).min(app.view_h.saturating_sub(1));
        match m.kind {
            MouseEventKind::ScrollUp => self.scroll += 3,
            MouseEventKind::ScrollDown => self.scroll = self.scroll.saturating_sub(3),
            MouseEventKind::Down(MouseButton::Left) => {
                // clicking a folded group's header line opens or closes it
                if (m.row as usize) < self.view_h {
                    if let Some((i, r)) = self.entry_at(row(self)) {
                        let e = &mut self.entries[i];
                        if e.kind == Kind::Group && r == usize::from(i > 0) {
                            e.expanded = !e.expanded;
                            e.ver += 1;
                            self.sel = None;
                            return;
                        }
                    }
                }
                self.sel = if (m.row as usize) < self.view_h {
                    let p = (row(self), m.column as usize);
                    Some(Sel { anchor: p, head: p })
                } else {
                    None
                };
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                // dragging past the top or bottom edge scrolls
                if m.row == 0 {
                    self.scroll += 1;
                } else if m.row as usize >= self.view_h {
                    self.scroll = self.scroll.saturating_sub(1);
                }
                // keep view_start in step with the scroll so the head lands on the right row
                let total = self.last_total;
                self.scroll = self.scroll.min(total.saturating_sub(self.view_h));
                self.view_start = total.saturating_sub(self.view_h + self.scroll);
                let p = (row(self), m.column as usize);
                if let Some(s) = &mut self.sel {
                    s.head = p;
                }
            }
            MouseEventKind::Up(MouseButton::Left) => {
                if let Some(s) = self.sel {
                    if s.anchor == s.head {
                        self.sel = None;
                        // a click (not a drag) on a long edit or write shows all of it, or folds it back
                        if let Some((i, _)) = self.entry_at(s.anchor.0) {
                            let e = &mut self.entries[i];
                            if e.expandable() {
                                e.expanded = !e.expanded;
                                e.ver += 1;
                            }
                        }
                    } else {
                        let text = self.selected_text(s);
                        if !text.is_empty() {
                            osc52(&text);
                            let n = text.chars().count();
                            self.flash = Some((format!("✓ copied {n} character{} to the clipboard", if n == 1 { "" } else { "s" }), Instant::now()));
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn selected_text(&mut self, s: Sel) -> String {
        let ((r0, _), (r1, _)) = s.ordered();
        let w = self.view_w;
        let mut rows: Vec<String> = vec![];
        let mut off = 0;
        for (i, e) in self.entries.iter_mut().enumerate() {
            let n = e.rows(w, i == 0);
            if off + n > r0 && off <= r1 {
                for (j, l) in e.lines(w, i == 0).iter().enumerate() {
                    let r = off + j;
                    let Some((from, to)) = s.cols(r) else { continue };
                    let mut t = String::new();
                    let mut col = 0;
                    for sp in &l.spans {
                        for c in sp.content.chars() {
                            if col >= from && col < to {
                                t.push(c);
                            }
                            col += c.width().unwrap_or(0);
                        }
                    }
                    rows.push(t.trim_end().to_string());
                }
            }
            off += n;
            if off > r1 {
                break;
            }
        }
        rows.join("\n").trim_matches('\n').to_string()
    }

    fn on_key(&mut self, k: KeyEvent) {
        self.sel = None;
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let alt = k.modifiers.contains(KeyModifiers::ALT);
        let is_ctrl_c = ctrl && k.code == KeyCode::Char('c');
        if !is_ctrl_c {
            self.ctrl_c = false;
        }
        // an extension's component takes every key; ctrl+c closes it regardless
        if let Some(c) = self.comps.last() {
            if is_ctrl_c {
                let c = self.comps.pop().unwrap();
                c.reply.ok(Value::Null);
            } else {
                let (key, text) = key_name(&k);
                host::get().to_component(&c.ext, &c.id, &key, &text);
            }
            return;
        }
        if !self.dialogs.is_empty() {
            return self.dialog_key(k);
        }
        if let Some(p) = self.panel.as_mut() {
            let page = self.view_h.saturating_sub(4).max(1);
            match k.code {
                KeyCode::Up => p.scroll = p.scroll.saturating_sub(1),
                KeyCode::Down => p.scroll += 1,
                KeyCode::PageUp => p.scroll = p.scroll.saturating_sub(page),
                KeyCode::PageDown | KeyCode::Char(' ') => p.scroll += page,
                KeyCode::Home => p.scroll = 0,
                KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') => self.panel = None,
                _ if is_ctrl_c => self.panel = None,
                _ => {
                    // typing closes the panel and goes on into the input
                    self.panel = None;
                    return self.on_key(k);
                }
            }
            return;
        }
        if is_ctrl_c {
            if self.picker.take().is_some() {
                self.end_theme_preview(None);
            } else if self.ask.is_some() {
                self.interrupt();
                self.answer(None);
            } else if self.busy.is_some() {
                self.interrupt();
            } else if !self.input.buf.is_empty() || self.prompt.is_some() {
                self.input.take();
                self.prompt = None;
            } else if self.ctrl_c {
                self.quit = true;
            } else {
                self.ctrl_c = true;
            }
            return;
        }

        // picker
        if let Some(p) = self.picker.as_mut() {
            let vis = p.visible();
            match k.code {
                KeyCode::Esc => {
                    self.picker = None;
                    self.end_theme_preview(None);
                    return;
                }
                KeyCode::Up => p.sel = p.sel.saturating_sub(1),
                KeyCode::Down => p.sel = (p.sel + 1).min(vis.len().saturating_sub(1)),
                KeyCode::PageUp => p.sel = p.sel.saturating_sub(10),
                KeyCode::PageDown => p.sel = (p.sel + 10).min(vis.len().saturating_sub(1)),
                KeyCode::Enter => {
                    if let Some(&i) = vis.get(p.sel) {
                        let cmd = p.items[i].1.clone();
                        self.picker = None;
                        self.end_theme_preview(Some(&cmd));
                        self.send(cmd);
                        return;
                    }
                }
                KeyCode::Backspace => {
                    p.filter.pop();
                    p.sel = 0;
                }
                KeyCode::Char(c) if !ctrl => {
                    p.filter.push(c);
                    p.sel = 0;
                }
                _ => {}
            }
            if self.theme_orig.is_some() {
                self.preview_theme();
            }
            return;
        }

        // permission prompt: single keys when the input is empty
        if self.ask.is_some() && self.input.buf.is_empty() {
            match k.code {
                KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => return self.answer(Some("y".into())),
                KeyCode::Char('a') | KeyCode::Char('A') => return self.answer(Some("a".into())),
                KeyCode::Char('o') | KeyCode::Char('O') => {
                    // yolo from here on: allow this and stop asking
                    self.mode.store(Mode::Yolo as u8, Ordering::Relaxed);
                    return self.answer(Some("y".into()));
                }
                KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => return self.answer(Some("n".into())),
                _ => {}
            }
        }
        if self.ask.is_some() && k.code == KeyCode::Enter && !alt {
            let t = self.input.take();
            return self.answer(Some(t));
        }

        // extensions: raw key listeners, then registered shortcuts
        if self.prompt.is_none() && self.ask.is_none() {
            let (key, text) = key_name(&k);
            let h = host::get();
            if !key.is_empty() && (h.terminal_input(&key, &text) || h.shortcut(&key)) {
                return;
            }
        }

        let comps = self.completions();
        let popup = comps.first().is_some_and(|c| !c.hint);
        match k.code {
            KeyCode::Esc => {
                if self.prompt.take().is_some() {
                    self.input.take();
                    if let Some(s) = self.stash.take() {
                        self.input.set(s);
                    }
                } else if !comps.is_empty() {
                    // closes the command list (or a command's hint) without interrupting
                    self.pop_dismissed = true;
                    self.ac = None;
                } else if self.busy.is_some() {
                    self.interrupt();
                }
            }
            // alt+v for terminals that keep ctrl+v to themselves
            KeyCode::Char('v') if ctrl || alt => self.paste_clipboard(),
            KeyCode::Char('t') if ctrl => {
                // takes effect from the next request, even mid-turn
                let e = (self.effort.load(Ordering::Relaxed) + 1) % EFFORTS.len() as u8;
                self.effort.store(e, Ordering::Relaxed);
                let _ = crate::config::edit_config(|c| {
                    c.insert("effort".into(), serde_json::json!(EFFORTS[e as usize]));
                });
            }
            KeyCode::BackTab => {
                let m = Mode::from_u8(self.mode.load(Ordering::Relaxed)).next();
                self.mode.store(m as u8, Ordering::Relaxed);
            }
            KeyCode::PageUp => self.scroll += self.view_h.saturating_sub(2).max(1),
            KeyCode::PageDown => self.scroll = self.scroll.saturating_sub(self.view_h.saturating_sub(2).max(1)),
            KeyCode::Up if popup => self.pop_sel = self.pop_sel.saturating_sub(1),
            KeyCode::Down if popup => self.pop_sel = (self.pop_sel + 1).min(comps.len() - 1),
            KeyCode::Tab if popup => {
                let c = &comps[self.pop_sel.min(comps.len() - 1)];
                self.accept(c);
            }
            KeyCode::Tab | KeyCode::Right if self.suggested().is_some() => {
                let s = self.suggested().unwrap_or_default().to_string();
                self.hist_pos = None;
                self.input.set(s);
            }
            KeyCode::Enter if popup && !alt => {
                let c = &comps[self.pop_sel.min(comps.len() - 1)];
                if c.is_cmd {
                    self.input.set(c.replacement.clone());
                    self.submit();
                } else {
                    self.accept(c);
                }
            }
            KeyCode::Enter if alt || k.modifiers.contains(KeyModifiers::SHIFT) => self.input.insert("\n"),
            KeyCode::Char('j') if ctrl => self.input.insert("\n"),
            KeyCode::Enter => {
                if self.input.buf[..self.input.cur].ends_with('\\') {
                    self.input.backspace();
                    self.input.insert("\n");
                } else {
                    self.submit();
                }
            }
            KeyCode::Char('d') if ctrl => {
                if self.input.buf.is_empty() {
                    self.quit = true;
                } else {
                    self.input.delete();
                }
            }
            KeyCode::Char('a') if ctrl => self.input.cur = self.input.line_start(),
            KeyCode::Char('e') if ctrl => self.input.cur = self.input.line_end(),
            KeyCode::Char('u') if ctrl => {
                let s = self.input.line_start();
                self.input.buf.replace_range(s..self.input.cur, "");
                self.input.cur = s;
            }
            KeyCode::Char('k') if ctrl => {
                let e = self.input.line_end();
                self.input.buf.replace_range(self.input.cur..e, "");
            }
            KeyCode::Char('w') if ctrl => self.input.delete_word(),
            KeyCode::Backspace if alt || ctrl => self.input.delete_word(),
            KeyCode::Char('l') if ctrl => {
                self.scroll = 0;
                self.repaint = true;
            }
            KeyCode::Char('o') if ctrl => {
                let expand = self.entries.iter().any(|e| e.kind == Kind::Group && !e.expanded) || !self.entries.iter().any(|e| e.kind == Kind::Group) && !self.tools_expanded;
                self.set_expanded(expand);
            }
            KeyCode::Backspace => self.input.backspace(),
            KeyCode::Delete => self.input.delete(),
            KeyCode::Left => self.input.cur = self.input.prev(),
            KeyCode::Right => self.input.cur = self.input.next(),
            KeyCode::Home => self.input.cur = self.input.line_start(),
            KeyCode::End => {
                if self.input.buf.is_empty() {
                    self.scroll = 0;
                } else {
                    self.input.cur = self.input.line_end();
                }
            }
            KeyCode::Up => {
                if !self.input.up() && !self.history.is_empty() && self.prompt.is_none() {
                    let pos = match self.hist_pos {
                        None => {
                            self.hist_draft = self.input.buf.clone();
                            self.history.len() - 1
                        }
                        Some(p) => p.saturating_sub(1),
                    };
                    self.hist_pos = Some(pos);
                    self.input.set(self.history[pos].clone());
                }
            }
            KeyCode::Down => {
                if !self.input.down() {
                    if let Some(p) = self.hist_pos {
                        if p + 1 < self.history.len() {
                            self.hist_pos = Some(p + 1);
                            self.input.set(self.history[p + 1].clone());
                        } else {
                            self.hist_pos = None;
                            let d = std::mem::take(&mut self.hist_draft);
                            self.input.set(d);
                        }
                    }
                }
            }
            KeyCode::Char(c) if !ctrl => {
                let mut b = [0u8; 4];
                self.input.insert(c.encode_utf8(&mut b));
                self.pop_dismissed = false;
                self.pop_sel = 0;
            }
            _ => {}
        }
        if matches!(k.code, KeyCode::Backspace | KeyCode::Delete) {
            self.pop_dismissed = false;
        }
        if matches!(k.code, KeyCode::Char(_) | KeyCode::Backspace | KeyCode::Delete) && !ctrl && !self.pop_dismissed {
            self.ext_autocomplete();
        }
    }

    fn paste(&mut self, s: String) {
        let s = s.replace("\r\n", "\n").replace('\r', "\n");
        if let Some(p) = self.picker.as_mut() {
            p.filter.push_str(s.trim());
            return;
        }
        if let Some(c) = self.comps.last() {
            host::get().to_component(&c.ext, &c.id, "paste", &s);
            return;
        }
        if let Some(d) = self.dialogs.front_mut() {
            match &mut d.kind {
                DKind::Text { buf, multiline, .. } => buf.insert(&if *multiline { s } else { s.replace('\n', " ") }),
                DKind::Select { filter, sel, .. } => {
                    filter.push_str(s.trim());
                    *sel = 0;
                }
                _ => {}
            }
            return;
        }
        self.input.insert(&s);
    }

    // ------------------------------------------------------------ clipboard & files

    /// Text pasted by the terminal. Dropping a file on a terminal pastes its path.
    fn on_paste(&mut self, s: String) {
        if self.picker.is_some() || self.prompt.is_some() || self.ask.is_some() || !self.comps.is_empty() || !self.dialogs.is_empty() {
            return self.paste(s);
        }
        if s.is_empty() {
            // some terminals send an empty paste when the clipboard holds an image
            return self.paste_clipboard();
        }
        let paths = paste::dropped(&s);
        let command = self.input.buf.starts_with(['!', '/']); // there a path is just a path
        if !command && !paths.is_empty() {
            if paths.iter().all(|p| p.is_file()) {
                return self.attach(&paths);
            }
            let named = |p: &PathBuf| p.extension().is_some() || p.to_string_lossy().contains(":\\");
            if paste::over_ssh() && self.input.buf.is_empty() && paths.iter().all(|p| !p.exists() && named(p)) {
                self.push(Entry::new(Kind::Note(Level::Dim), "That path isn't on this machine. If it's a file on your computer, /paste link gives you a page to send it from.".into()));
            }
        }
        self.paste(s);
    }

    /// Mention files in the message. Images are copied right away, since a screenshot
    /// dragged from its preview is gone moments later.
    fn attach(&mut self, paths: &[PathBuf]) {
        for p in paths {
            if scratch::is_image(p) {
                let name = p.file_name().unwrap_or_default().to_string_lossy();
                match std::fs::read(p).map_err(|e| e.to_string()).and_then(|b| scratch::save(&name, &b)) {
                    Ok(n) => self.mention(&n),
                    Err(e) => self.push(Entry::new(Kind::Note(Level::Error), format!("{}: {e}", p.display()))),
                }
            } else {
                self.mention(&p.display().to_string());
            }
        }
    }

    fn mention(&mut self, path: &str) {
        let m = if path.contains(char::is_whitespace) { format!("@\"{path}\" ") } else { format!("@{path} ") };
        if self.ask.is_some() || self.prompt.is_some() {
            // the message is put aside while the input is used for something else
            let s = self.stash.get_or_insert_default();
            if !s.is_empty() && !s.ends_with(char::is_whitespace) {
                s.push(' ');
            }
            s.push_str(&m);
            return;
        }
        if !self.input.buf[..self.input.cur].is_empty() && !self.input.buf[..self.input.cur].ends_with(char::is_whitespace) {
            self.input.insert(" ");
        }
        self.input.insert(&m);
        self.pop_dismissed = false;
    }

    /// Ctrl+V: the clipboard of the machine the user is at, however nib can get to it.
    fn paste_clipboard(&mut self) {
        if self.clip_wait.is_some() {
            return;
        }
        if paste::has_desktop() {
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || tx.send(paste::system()));
            self.clip_wait = Some(rx);
            return;
        }
        if *self.osc_clip.get_or_insert_with(paste::terminal_supported) {
            self.osc_due = true;
            self.flash = Some(("reading the clipboard… (your terminal may ask you to allow it)".into(), Instant::now()));
            return;
        }
        self.paste_link();
    }

    fn paste_terminal(&mut self) {
        self.osc_due = false;
        let r = paste::terminal();
        self.flash = None;
        // over SSH, copied files are on the user's computer, out of the terminal's reach
        if matches!(r, Ok(Some(Clip::Files(_)))) && paste::over_ssh() {
            self.push(Entry::new(Kind::Note(Level::Dim), "The clipboard has files from your computer, which the terminal can't send.".into()));
            return self.paste_link();
        }
        self.got_clip(r);
    }

    fn got_clip(&mut self, r: Result<Option<Clip>, String>) {
        let flash = |s: &str| Some((s.to_string(), Instant::now()));
        match r {
            Ok(Some(Clip::Text(s))) => self.paste(s),
            Ok(Some(_)) if self.prompt.is_some() => self.flash = flash("only text can be pasted here"),
            Ok(Some(Clip::Image(b))) => match scratch::save("image.png", &b) {
                Ok(n) => self.mention(&n),
                Err(e) => self.push(Entry::new(Kind::Note(Level::Error), e)),
            },
            Ok(Some(Clip::Files(f))) => self.attach(&f),
            Ok(None) => self.flash = flash("nothing to paste in the clipboard"),
            Err(e) => self.push(Entry::new(Kind::Note(Level::Warn), format!("Can't paste: {e}. /paste link works from any browser."))),
        }
    }

    /// Show a link to a page that takes files, for terminals that can't pass them on.
    fn paste_link(&mut self) {
        if !self.page.as_ref().is_some_and(|p| p.renew()) {
            match paste::Page::open(self.uploads.0.clone()) {
                Ok(p) => self.page = Some(p),
                Err(e) => return self.push(Entry::new(Kind::Note(Level::Error), format!("can't open a paste page: {e}"))),
            }
        }
        let msg = self.page.as_ref().map(|p| p.message()).unwrap_or_default();
        self.push(Entry::new(Kind::Note(Level::Info), msg));
        self.scroll = 0;
    }

    /// Take in what arrived from the clipboard or the paste page.
    fn poll_paste(&mut self) -> bool {
        let mut any = false;
        while let Ok(name) = self.uploads.1.try_recv() {
            self.mention(&name);
            any = true;
        }
        if let Some(rx) = &self.clip_wait {
            match rx.try_recv() {
                Ok(r) => {
                    self.clip_wait = None;
                    self.got_clip(r);
                    any = true;
                }
                Err(TryRecvError::Disconnected) => self.clip_wait = None,
                Err(TryRecvError::Empty) => {}
            }
        }
        any
    }

    // ------------------------------------------------------------ drawing

    fn draw(&mut self, f: &mut Frame) {
        let area = f.area();
        term::WIDTH.store(area.width.saturating_sub(2) as usize, Ordering::Relaxed);
        let width = area.width;
        let quarter = (area.height / 4).max(1);
        // an inline component replaces the input
        let inline = self.comps.iter().rposition(|c| !c.overlay);
        let (input_lines, cursor) = match inline {
            Some(i) => (ansi_lines(&self.comps[i].lines, width), None),
            None => {
                let (l, c) = self.input_view(width);
                (l, Some(c))
            }
        };
        let max_in = if inline.is_some() { area.height.saturating_sub(4).max(1) } else { 10 };
        let input_h = (input_lines.len() as u16).clamp(1, max_in);
        let header: Vec<Line> = self.header.as_ref().map(|(_, l)| ansi_lines(l, width)).unwrap_or_default();
        let above: Vec<Line> = self.widgets.iter().filter(|w| !w.below).flat_map(|w| ansi_lines(&w.lines, width)).collect();
        let below: Vec<Line> = self.widgets.iter().filter(|w| w.below).flat_map(|w| ansi_lines(&w.lines, width)).collect();
        let footer: Option<Vec<Line>> = self.footer.as_ref().map(|(_, l)| ansi_lines(l, width));
        let header_h = (header.len() as u16).min(quarter);
        let above_h = (above.len() as u16).min(quarter);
        let below_h = (below.len() as u16).min(quarter);
        let status_h = footer.as_ref().map(|f| (f.len() as u16).min(quarter)).unwrap_or(1);
        let bottom = 1 + above_h + 1 + input_h + below_h + status_h;
        let trans_h = area.height.saturating_sub(bottom + header_h);
        let mut y = 0;
        let mut next = |h: u16| {
            let r = Rect { x: 0, y, width, height: h }.intersection(area);
            y += h;
            r
        };
        let header_r = next(header_h);
        let trans = next(trans_h);
        let activity = next(1);
        let above_r = next(above_h);
        let border = next(1);
        let input = next(input_h);
        let below_r = next(below_h);
        let status = next(status_h);
        self.view_y = trans.y;

        f.render_widget(Paragraph::new(header), header_r);
        self.draw_transcript(f, trans);
        self.draw_activity(f, activity);
        f.render_widget(Paragraph::new(above), above_r);

        // input border with title
        let title = match &self.prompt {
            Some((t, ..)) => format!(" {t} "),
            None if self.ask.is_some() => " type instructions to deny with feedback ".into(),
            None => String::new(),
        };
        let bcolor = if self.prompt.is_some() || self.ask.is_some() { tc("warning") } else { tc("border") };
        f.render_widget(
            Block::default().borders(Borders::TOP).border_style(Style::default().fg(bcolor)).title(Span::styled(title, Style::default().fg(tc("warning")))),
            border,
        );
        let skip = cursor.map(|c| (c.0 as u16 + 1).saturating_sub(input_h) as usize).unwrap_or(0);
        let shown: Vec<Line> = input_lines.into_iter().skip(skip).collect();
        f.render_widget(Paragraph::new(shown), input);
        f.render_widget(Paragraph::new(below), below_r);
        match footer {
            Some(lines) => f.render_widget(Paragraph::new(lines), status),
            None => self.draw_status(f, status),
        }
        let free = self.picker.is_none() && self.panel.is_none() && self.dialogs.is_empty() && self.comps.is_empty();
        if let (true, Some(c)) = (free, cursor) {
            f.set_cursor_position((input.x + c.1 as u16, input.y + (c.0 - skip) as u16));
        }

        // popups over the bottom of the transcript
        if let Some(p) = &self.picker {
            draw_picker(f, p, trans);
        } else if let Some(p) = self.panel.as_mut() {
            draw_panel(f, p, trans);
        } else if let Some(d) = self.dialogs.front() {
            if let Some(pos) = draw_dialog(f, d, trans) {
                f.set_cursor_position(pos);
            }
        } else if self.comps.is_empty() {
            let comps = self.completions();
            if !comps.is_empty() {
                let sel = self.pop_sel.min(comps.len() - 1);
                let h = (comps.len() as u16).min(10);
                let r = Rect { x: 0, y: (trans.y + trans.height).saturating_sub(h + 1), width, height: (h + 1).min(trans.height) };
                f.render_widget(Clear, r);
                let first = sel.saturating_sub(h as usize - 1);
                let mut lines = vec![Line::from(Span::styled("─".repeat(width as usize), Style::default().fg(tc("border"))))];
                for (i, c) in comps.iter().enumerate().skip(first).take(h as usize) {
                    let st = if i == sel { sel_style() } else { Style::default() };
                    lines.push(Line::from(vec![
                        Span::styled(format!(" {:<12}", c.label), st.add_modifier(Modifier::BOLD)),
                        Span::styled(format!(" {}", c.desc), if i == sel { st } else { Style::default().fg(tc("dim")) }),
                    ]));
                }
                f.render_widget(Paragraph::new(lines), r);
            }
        }
        // overlay components on top of everything
        for c in self.comps.iter().filter(|c| c.overlay) {
            let max_w = area.width.saturating_sub(4).max(1);
            let w = c.width.unwrap_or(80).min(max_w);
            let max_h = c.max_height.unwrap_or(u16::MAX).min(area.height.saturating_sub(2)).max(1);
            let h = (c.lines.len() as u16).clamp(1, max_h);
            let m = c.margin;
            let x = match c.anchor.as_str() {
                a if a.ends_with("left") => m,
                a if a.ends_with("right") => area.width.saturating_sub(w + m),
                _ => (area.width.saturating_sub(w)) / 2,
            };
            let y = match c.anchor.as_str() {
                a if a.starts_with("top") => m,
                a if a.starts_with("bottom") => area.height.saturating_sub(h + m),
                _ => (area.height.saturating_sub(h)) / 2,
            };
            let r = Rect { x, y, width: w, height: h }.intersection(area);
            f.render_widget(Clear, r);
            f.render_widget(Paragraph::new(ansi_lines(&c.lines, w)), r);
        }
    }

    fn draw_transcript(&mut self, f: &mut Frame, area: Rect) {
        let h = area.height as usize;
        self.view_h = h;
        let mut total = 0;
        for (i, e) in self.entries.iter_mut().enumerate() {
            total += e.rows(area.width, i == 0);
        }
        if total > self.last_total && self.scroll > 0 {
            self.scroll += total - self.last_total;
        }
        self.last_total = total;
        self.scroll = self.scroll.min(total.saturating_sub(h));
        let start = total.saturating_sub(h + self.scroll);
        let end = (start + h).min(total);
        let mut out: Vec<Line> = Vec::with_capacity(h);
        let mut off = 0;
        // rendered lines are kept only for entries within a few screens of the view
        let (keep_a, keep_b) = (start.saturating_sub(3 * h), end + 3 * h);
        for (i, e) in self.entries.iter_mut().enumerate() {
            let n = e.rows(area.width, i == 0);
            let (a, b) = (off, off + n);
            if b > start && a < end {
                let ls = e.lines(area.width, i == 0);
                let from = start.saturating_sub(a);
                let to = (end - a).min(ls.len());
                out.extend(ls[from..to].iter().cloned());
            }
            if b < keep_a || a > keep_b {
                e.cache = None;
            }
            off = b;
        }
        f.render_widget(Paragraph::new(out), area);
        self.view_start = start;
        self.view_w = area.width;
        if let Some(sel) = self.sel {
            let buf = f.buffer_mut();
            for r in 0..(end - start) {
                if let Some((from, to)) = sel.cols(start + r) {
                    for x in from..to.min(area.width as usize) {
                        if let Some(c) = buf.cell_mut((area.x + x as u16, area.y + r as u16)) {
                            c.set_style(Style::default().add_modifier(Modifier::REVERSED));
                        }
                    }
                }
            }
        }
        if self.scroll > 0 && area.height > 0 {
            let msg = format!(" ↓ {} more lines · pgdn / end ", self.scroll);
            let w = msg.chars().count() as u16;
            let r = Rect { x: area.width.saturating_sub(w + 1), y: area.y + area.height - 1, width: w.min(area.width), height: 1 };
            f.render_widget(Paragraph::new(Span::styled(msg, Style::default().fg(tc("selected_fg")).bg(tc("dim")))), r);
        }
    }

    fn draw_activity(&self, f: &mut Frame, area: Rect) {
        let dim = Style::default().fg(tc("dim"));
        let line = if let Some((always, _)) = &self.ask {
            let k = Style::default().fg(tc("warning")).add_modifier(Modifier::BOLD);
            Line::from(vec![
                Span::styled(" Allow? ", k),
                Span::styled("[y]", k),
                Span::raw(" yes  "),
                Span::styled("[a]", k),
                Span::raw(format!(" {always}  ")),
                Span::styled("[n]", k),
                Span::raw(" no  "),
                Span::styled("[o]", k),
                Span::raw(" yolo mode"),
            ])
        } else if self.busy.is_some() && !self.working_visible {
            Line::default()
        } else if let Some((label, t0)) = &self.busy {
            let ms = self.started.elapsed().as_millis();
            let frame = match &self.indicator {
                Some((frames, every)) => frames[(ms / *every as u128) as usize % frames.len()].clone(),
                None => SPIN[(ms / 90) as usize % SPIN.len()].to_string(),
            };
            let label = match (&self.working_msg, &self.thinking_label) {
                (Some(m), _) => m.clone(),
                (None, Some(t)) if label == "thinking" => t.clone(),
                _ => label.clone(),
            };
            let mut spans = vec![
                Span::styled(format!(" {frame} "), Style::default().fg(tc("special"))),
                Span::styled(format!("{label}… "), Style::default().fg(tc("special"))),
                Span::styled(format!("{}s · esc to interrupt", t0.elapsed().as_secs()), dim),
            ];
            if self.queued > 0 {
                spans.push(Span::styled(format!(" · {} queued", self.queued), Style::default().fg(tc("accent"))));
            }
            Line::from(spans)
        } else if let Some((msg, _)) = &self.flash {
            Line::from(Span::styled(format!(" {msg}"), Style::default().fg(tc("success"))))
        } else if self.ctrl_c {
            Line::from(Span::styled(" press ctrl+c again to quit", Style::default().fg(tc("warning"))))
        } else {
            Line::from(Span::styled(" / commands · @ files · ctrl+v paste · ! shell · shift+tab mode · ctrl+t effort · ctrl+o tools", dim))
        };
        f.render_widget(Paragraph::new(line), area);
    }

    fn draw_status(&self, f: &mut Frame, area: Rect) {
        let s = &self.status;
        let mode = Mode::from_u8(self.mode.load(Ordering::Relaxed));
        let mcolor = match mode {
            Mode::Ask => tc("dim"),
            Mode::Edits => tc("warning"),
            Mode::Yolo => tc("error"),
            Mode::Auto => tc("info"),
        };
        let mut left = vec![
            Span::styled(format!(" {} ", s.spec), Style::default().fg(tc("accent"))),
            Span::styled(
                format!("· {} effort ", EFFORTS[(self.effort.load(Ordering::Relaxed) as usize).min(EFFORTS.len() - 1)]),
                Style::default().fg(tc("special")),
            ),
            Span::styled(format!("· {} mode ", mode.name()), Style::default().fg(mcolor)),
        ];
        if !s.key_ok {
            left.push(Span::styled("· no API key: /login ", Style::default().fg(tc("error"))));
        }
        let pct = if s.window > 0 { s.ctx as f64 * 100.0 / s.window as f64 } else { 0.0 };
        let mut right = format!("ctx {}/{} {:.0}%", crate::agent::fmt_tokens(s.ctx), crate::agent::fmt_tokens(s.window), pct);
        if s.cost > 0.0 {
            right.push_str(&format!(" · {}", crate::agent::fmt_cost(s.cost)));
        } else if !s.cost_note.is_empty() {
            right.push_str(&format!(" · {}", s.cost_note));
        }
        right.push(' ');
        // extension statuses fill the gap, as many as fit
        let span_w = |v: &[Span]| v.iter().map(|sp| sp.content.chars().map(|c| c.width().unwrap_or(0)).sum::<usize>()).sum::<usize>();
        for (_, _, text) in &self.statuses {
            let cells = parse_ansi(text).into_iter().next().unwrap_or_default();
            let mut add = vec![Span::styled("· ", Style::default().fg(tc("dim")))];
            add.extend(to_line(&cells).spans);
            add.push(Span::raw(" "));
            if span_w(&left) + span_w(&add) + right.chars().count() + 1 <= area.width as usize {
                left.extend(add);
            }
        }
        let lw: usize = left.iter().map(|sp| sp.content.chars().count()).sum();
        let pad = (area.width as usize).saturating_sub(lw + right.chars().count());
        let ccolor = if pct > 70.0 { tc("warning") } else { tc("dim") };
        left.push(Span::raw(" ".repeat(pad)));
        left.push(Span::styled(right, Style::default().fg(ccolor)));
        f.render_widget(Paragraph::new(Line::from(left)), area);
    }

    /// The suggested next message, while the input is free to show and take it.
    fn suggested(&self) -> Option<&str> {
        self.suggestion.as_deref().filter(|_| self.input.buf.is_empty() && self.prompt.is_none() && self.ask.is_none())
    }

    /// Wrapped input lines plus the cursor's (row, col).
    fn input_view(&self, width: u16) -> (Vec<Line<'static>>, (usize, usize)) {
        let secret = matches!(self.prompt, Some((_, true, _)));
        let prompt_style = Style::default().fg(tc("accent")).add_modifier(Modifier::BOLD);
        let (mut lines, cursor) = render_buf(&self.input, width, secret, Span::styled("› ", prompt_style), "  ");
        if self.input.buf.is_empty() && self.prompt.is_none() && self.ask.is_none() {
            let dim = Style::default().fg(tc("dim"));
            match self.suggested() {
                Some(s) => {
                    lines[0].spans.push(Span::styled(term::clip(s, (width as usize).saturating_sub(9).max(8)), dim.add_modifier(Modifier::ITALIC)));
                    lines[0].spans.push(Span::styled("  ⇥ tab", dim));
                }
                None => lines[0].spans.push(Span::styled("ask anything, or / for commands", dim)),
            }
        }
        (lines, cursor)
    }
}

/// /cost, /help and the like, over the transcript until Esc.
fn draw_panel(f: &mut Frame, p: &mut Panel, area: Rect) {
    let r = Rect { x: 1, y: area.y, width: area.width.saturating_sub(2), height: area.height }.intersection(area);
    if r.height < 3 {
        return;
    }
    f.render_widget(Clear, r);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(tc("accent")))
        .title(Span::styled(format!(" {} ", p.title), Style::default().fg(tc("accent")).add_modifier(Modifier::BOLD)))
        .title_bottom(Span::styled(" esc close · ↑↓ scroll ", Style::default().fg(tc("dim"))));
    let inner = block.inner(r);
    f.render_widget(block, r);
    let inner = Rect { x: inner.x + 1, width: inner.width.saturating_sub(2), ..inner };
    let mut lines = vec![];
    for l in parse_ansi(p.text.trim_end()) {
        lines.extend(wrap(&l, inner.width as usize));
    }
    let h = inner.height as usize;
    p.scroll = p.scroll.min(lines.len().saturating_sub(h));
    let shown: Vec<Line> = lines.into_iter().skip(p.scroll).take(h).collect();
    f.render_widget(Paragraph::new(shown), inner);
}

/// An extension's dialog over the bottom of the transcript. Returns where the cursor goes.
fn draw_dialog(f: &mut Frame, d: &Dialog, area: Rect) -> Option<(u16, u16)> {
    let iw = area.width.saturating_sub(4);
    let dim = Style::default().fg(tc("dim"));
    let mut lines: Vec<Line> = vec![];
    let mut cursor = None;
    let mut sel_row = 0;
    let hint = match &d.kind {
        DKind::Select { opts, sel, filter } => {
            if !filter.is_empty() {
                lines.push(Line::from(vec![Span::styled("filter: ", dim), Span::raw(filter.clone())]));
            }
            let vis = select_visible(opts, filter);
            let sel = (*sel).min(vis.len().saturating_sub(1));
            for (n, &i) in vis.iter().enumerate() {
                let (label, _, desc) = &opts[i];
                if n == sel {
                    sel_row = lines.len();
                }
                let st = if n == sel { sel_style() } else { Style::default() };
                let mut text = format!(" {label}");
                if !desc.is_empty() {
                    text.push_str(&format!("  {desc}"));
                }
                let text: String = text.chars().take(iw as usize).collect();
                if n == sel {
                    lines.push(Line::from(Span::styled(format!("{text:<width$}", width = iw as usize), st)));
                } else {
                    let mut spans = vec![Span::raw(format!(" {label}"))];
                    if !desc.is_empty() {
                        spans.push(Span::styled(format!("  {desc}"), dim));
                    }
                    lines.push(Line::from(spans));
                }
            }
            if vis.is_empty() {
                lines.push(Line::from(Span::styled("(no matches)", dim)));
            }
            " ↑↓ move · enter select · type to filter · esc cancel "
        }
        DKind::Confirm { message, yes } => {
            for l in parse_ansi(message) {
                lines.extend(wrap(&l, iw as usize));
            }
            if !message.is_empty() {
                lines.push(Line::default());
            }
            let (on, off) = (sel_style().add_modifier(Modifier::BOLD), Style::default());
            lines.push(Line::from(vec![
                Span::styled(" Yes ", if *yes { on } else { off }),
                Span::raw("  "),
                Span::styled(" No ", if *yes { off } else { on }),
            ]));
            sel_row = lines.len() - 1;
            " y yes · n no · ←→ choose · esc cancel "
        }
        DKind::Text { placeholder, secret, multiline, buf } => {
            let (mut l, c) = render_buf(buf, iw, *secret, Span::raw(""), "");
            if buf.buf.is_empty() && !placeholder.is_empty() {
                l[0].spans.push(Span::styled(placeholder.clone(), dim));
            }
            lines = l;
            sel_row = c.0;
            cursor = Some(c);
            if *multiline { " ctrl+s save · esc cancel " } else { " enter submit · esc cancel " }
        }
    };
    let max_rows = if matches!(d.kind, DKind::Text { multiline: true, .. }) { 16 } else { 12 };
    let rows = (lines.len() as u16).clamp(1, max_rows).min(area.height.saturating_sub(2).max(1));
    let h = rows + 2;
    let r = Rect { x: 1, y: area.y + area.height.saturating_sub(h), width: area.width.saturating_sub(2), height: h }.intersection(area);
    f.render_widget(Clear, r);
    let mut title = vec![Span::styled(format!(" {} ", d.title), Style::default().fg(tc("accent")).add_modifier(Modifier::BOLD))];
    if let Some(t) = d.deadline {
        let left = t.saturating_duration_since(Instant::now()).as_secs() + 1;
        title.push(Span::styled(format!("{left}s "), Style::default().fg(tc("warning"))));
    }
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(tc("accent")))
        .title(Line::from(title))
        .title_bottom(Span::styled(hint, dim));
    let inner = block.inner(r);
    f.render_widget(block, r);
    let inner = Rect { x: inner.x + 1, width: inner.width.saturating_sub(1), ..inner };
    let skip = (sel_row + 1).saturating_sub(inner.height as usize);
    let shown: Vec<Line> = lines.into_iter().skip(skip).take(inner.height as usize).collect();
    f.render_widget(Paragraph::new(shown), inner);
    cursor.map(|(row, col)| (inner.x + col as u16, inner.y + (row - skip) as u16))
}

fn draw_picker(f: &mut Frame, p: &Picker, area: Rect) {
    let vis = p.visible();
    let h = (vis.len() as u16 + 3).clamp(4, area.height.min(18));
    let r = Rect { x: 1, y: area.y + area.height.saturating_sub(h), width: area.width.saturating_sub(2), height: h };
    f.render_widget(Clear, r);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(tc("accent")))
        .title(Span::styled(format!(" {} ", p.title), Style::default().fg(tc("accent")).add_modifier(Modifier::BOLD)))
        .title_bottom(Span::styled(" ↑↓ move · enter select · esc close ", Style::default().fg(tc("dim"))));
    let inner = block.inner(r);
    f.render_widget(block, r);
    let mut lines = vec![Line::from(vec![
        Span::styled("filter: ", Style::default().fg(tc("dim"))),
        Span::raw(p.filter.clone()),
        Span::styled("▏", Style::default().fg(tc("accent"))),
    ])];
    let rows = inner.height.saturating_sub(1) as usize;
    let sel = p.sel.min(vis.len().saturating_sub(1));
    let first = sel.saturating_sub(rows.saturating_sub(1));
    for (n, &i) in vis.iter().enumerate().skip(first).take(rows) {
        let st = if n == sel { sel_style() } else { Style::default() };
        let label: String = p.items[i].0.chars().take(inner.width as usize).collect();
        lines.push(Line::from(Span::styled(format!("{label:<width$}", width = inner.width as usize), st)));
    }
    if vis.is_empty() {
        lines.push(Line::from(Span::styled("(no matches)", Style::default().fg(tc("dim")))));
    }
    f.render_widget(Paragraph::new(lines), inner);
}

fn restore() {
    // give the tab its old title back (xterm's title stack; ignored where unsupported)
    use std::io::Write;
    let _ = std::io::stdout().write_all(b"\x1b[23;0t");
    let _ = execute!(std::io::stdout(), PopKeyboardEnhancementFlags);
    let _ = ct::disable_raw_mode();
    let _ = execute!(std::io::stdout(), DisableBracketedPaste, DisableMouseCapture, LeaveAlternateScreen, ratatui::crossterm::cursor::Show);
}

/// Run the UI until the user quits. `rx` carries agent events; lines the user
/// submits go to `cmd_tx`.
pub fn run(rx: Receiver<Ev>, cmd_tx: Sender<In>, mode: Arc<AtomicU8>, effort: Arc<AtomicU8>, cwd: PathBuf) -> std::io::Result<()> {
    ct::enable_raw_mode()?;
    let mut stdout = std::io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture, EnableBracketedPaste)?;
    // Lets terminals that speak the kitty keyboard protocol (kitty, WezTerm, Ghostty, foot,
    // iTerm2, Alacritty…) report shift+enter distinctly; others ignore it.
    let _ = execute!(stdout, PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES));
    {
        use std::io::Write;
        let _ = stdout.write_all(b"\x1b[22;0t"); // save the current title
    }
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore();
        prev(info);
    }));
    let mut terminal = Terminal::new(CrosstermBackend::new(stdout))?;
    let history: Vec<String> = std::fs::read_to_string(history_path())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    let mut app = App {
        entries: vec![],
        input: Input::default(),
        stash: None,
        history,
        hist_pos: None,
        hist_draft: String::new(),
        scroll: 0,
        last_total: 0,
        trimmed: 0,
        view_h: 20,
        busy: None,
        status: Status::default(),
        mode,
        effort,
        queued: 0,
        ask: None,
        picker: None,
        prompt: None,
        pop_sel: 0,
        pop_dismissed: false,
        ctrl_c: false,
        quit: false,
        cmd_tx,
        cwd,
        started: Instant::now(),
        view_start: 0,
        view_w: 0,
        sel: None,
        flash: None,
        repaint: false,
        ext_cmds: vec![],
        panel: None,
        theme_orig: None,
        statuses: vec![],
        widgets: vec![],
        header: None,
        footer: None,
        working_msg: None,
        working_visible: true,
        indicator: None,
        thinking_label: None,
        tools_expanded: false,
        dialogs: VecDeque::new(),
        comps: vec![],
        ac: None,
        ac_wait: None,
        view_y: 0,
        topic: None,
        replace_at: None,
        ext_title: None,
        suggestion: None,
        shown_title: String::new(),
        clip_wait: None,
        uploads: std::sync::mpsc::channel(),
        page: None,
        osc_clip: None,
        osc_due: false,
    };
    let mut dirty = true;
    let mut last_draw = Instant::now();
    let mut theme_check = Instant::now();
    if let Ok((w, h)) = ct::size() {
        host::get().resized(w, h);
    }
    let result = (|| -> std::io::Result<()> {
        loop {
            loop {
                match rx.try_recv() {
                    Ok(ev) => {
                        app.on_event(ev);
                        dirty = true;
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        app.quit = true;
                        break;
                    }
                }
            }
            if app.quit {
                return Ok(());
            }
            if app.flash.as_ref().is_some_and(|(_, t)| t.elapsed() >= Duration::from_secs(2)) {
                app.flash = None;
                dirty = true;
            }
            if app.busy.is_some() && last_draw.elapsed() >= Duration::from_millis(100) {
                dirty = true;
            }
            if app.poll_paste() {
                dirty = true;
            }
            if app.poll_autocomplete() {
                dirty = true;
            }
            if let Some(d) = app.dialogs.front() {
                if d.deadline.is_some_and(|t| Instant::now() >= t) {
                    app.dialogs.pop_front().unwrap().cancel();
                    dirty = true;
                } else if d.deadline.is_some() && last_draw.elapsed() >= Duration::from_millis(250) {
                    dirty = true;
                }
            }
            if theme_check.elapsed() >= Duration::from_secs(1) {
                theme_check = Instant::now();
                // a theme file being edited (by the user or the model) shows up live
                if app.theme_orig.is_none() && crate::theme::refresh() {
                    app.retheme();
                    host::get().theme_changed();
                    dirty = true;
                }
            }
            if app.repaint {
                app.repaint = false;
                terminal.clear()?;
                dirty = true;
            }
            app.update_title();
            if dirty {
                terminal.draw(|f| app.draw(f))?;
                last_draw = Instant::now();
                dirty = false;
            }
            if app.osc_due {
                app.paste_terminal();
                dirty = true;
                continue;
            }
            if event::poll(Duration::from_millis(30))? {
                loop {
                    match event::read()? {
                        Event::Key(k) if k.kind != KeyEventKind::Release => app.on_key(k),
                        Event::Paste(s) => app.on_paste(s),
                        Event::Mouse(m) => app.on_mouse(m),
                        Event::Resize(w, h) => host::get().resized(w, h),
                        _ => {}
                    }
                    if app.quit || !event::poll(Duration::ZERO)? {
                        break;
                    }
                }
                dirty = true;
            }
        }
    })();
    restore();
    let keep: Vec<&String> = app.history.iter().rev().take(500).collect::<Vec<_>>().into_iter().rev().collect();
    let _ = std::fs::create_dir_all(crate::config::data_dir());
    let _ = std::fs::write(history_path(), serde_json::to_string(&keep).unwrap_or_default());
    result
}

#[cfg(test)]
mod title_tests {
    use super::topic_of;

    #[test]
    fn topics_are_short() {
        assert_eq!(topic_of("fix the fan curve"), "fix the fan curve");
        assert_eq!(topic_of("\n  look at @src/main.rs please\nmore"), "look at please");
        let t = topic_of("make yourself a tool that shows the CPU temperature in the status bar");
        assert!(t.ends_with('…') && t.chars().count() <= 41, "{t}");
    }
}

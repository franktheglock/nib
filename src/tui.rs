//! Full-screen terminal UI: scrollable transcript, multi-line input with history and
//! completion, pickers, inline permission prompts and a status bar.

use crate::agent::{Ev, Level, Mode, Status, COMMANDS, EFFORTS};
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
use std::sync::mpsc::{Receiver, Sender, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, Instant};
use unicode_width::UnicodeWidthChar;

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
}

impl Entry {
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
                let mut s = format!("{bullet}●{} {}{}{}", reset(), bold(), self.header_text(), reset());
                let pv = self.preview.trim_end();
                if !pv.is_empty() {
                    s.push('\n');
                    s.push_str(pv);
                }
                if let Some((r, err)) = &self.result {
                    let color = if *err { red() } else { dim() };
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

fn parse_ansi(s: &str) -> Vec<Vec<Cell>> {
    let mut lines = vec![vec![]];
    let mut st = Style::default();
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            '\x1b' if it.peek() == Some(&'[') => {
                it.next();
                let mut code = String::new();
                for d in it.by_ref() {
                    if d.is_ascii_alphabetic() {
                        break;
                    }
                    code.push(d);
                }
                for part in code.split(';') {
                    st = match part {
                        "" | "0" => Style::default(),
                        "1" => st.add_modifier(Modifier::BOLD),
                        "2" => st.add_modifier(Modifier::DIM),
                        "3" => st.add_modifier(Modifier::ITALIC),
                        "22" => st.remove_modifier(Modifier::BOLD | Modifier::DIM),
                        "23" => st.remove_modifier(Modifier::ITALIC),
                        "31" => st.fg(Color::Red),
                        "32" => st.fg(Color::Green),
                        "33" => st.fg(Color::Yellow),
                        "34" => st.fg(Color::Blue),
                        "35" => st.fg(Color::Magenta),
                        "36" => st.fg(Color::Cyan),
                        "90" => st.fg(Color::DarkGray),
                        "39" => Style { fg: None, ..st },
                        _ => st,
                    };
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
    cmd_tx: Sender<String>,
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
                self.push(e);
            }
            Ev::ToolDone { summary, error } => {
                if let Some(e) = self.entries.iter_mut().rev().find(|e| e.kind == Kind::Tool && e.result.is_none()) {
                    e.result = Some((summary, error));
                    e.live = String::new();
                    e.ver += 1;
                }
            }
            Ev::Commands(c) => self.ext_cmds = c,
            Ev::ToolOutput(t) => {
                if let Some(e) = self.entries.iter_mut().rev().find(|e| e.kind == Kind::Tool && e.result.is_none()) {
                    e.live = t;
                    e.ver += 1;
                }
            }
            Ev::Note(level, s) => self.push(Entry::new(Kind::Note(level), s)),
            Ev::User(s) => {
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
            Ev::Clear => {
                self.entries.clear();
                self.trimmed = 0;
                self.scroll = 0;
                self.last_total = 0;
            }
            Ev::TurnEnd(s) => {
                self.fold_tools();
                self.push(Entry::new(Kind::Turn, s));
            }
        }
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
        let _ = self.cmd_tx.send(line);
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
        let secret = t.starts_with("/login ") && t.split_whitespace().count() > 2;
        if !secret && self.history.last() != Some(&t) {
            self.history.push(t.clone());
        }
        self.scroll = 0;
        if t == "/exit" || t == "/quit" {
            self.quit = true;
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
                    } else {
                        let text = self.selected_text(s);
                        if !text.is_empty() {
                            osc52(&text);
                            let n = text.chars().count();
                            self.flash = Some((format!("copied {n} character{}", if n == 1 { "" } else { "s" }), Instant::now()));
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
        if is_ctrl_c {
            if self.picker.take().is_some() {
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
                KeyCode::Esc => self.picker = None,
                KeyCode::Up => p.sel = p.sel.saturating_sub(1),
                KeyCode::Down => p.sel = (p.sel + 1).min(vis.len().saturating_sub(1)),
                KeyCode::PageUp => p.sel = p.sel.saturating_sub(10),
                KeyCode::PageDown => p.sel = (p.sel + 10).min(vis.len().saturating_sub(1)),
                KeyCode::Enter => {
                    if let Some(&i) = vis.get(p.sel) {
                        let cmd = p.items[i].1.clone();
                        self.picker = None;
                        self.send(cmd);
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
            return;
        }

        // permission prompt: single keys when the input is empty
        if self.ask.is_some() && self.input.buf.is_empty() {
            match k.code {
                KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => return self.answer(Some("y".into())),
                KeyCode::Char('a') | KeyCode::Char('A') => return self.answer(Some("a".into())),
                KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => return self.answer(Some("n".into())),
                _ => {}
            }
        }
        if self.ask.is_some() && k.code == KeyCode::Enter && !alt {
            let t = self.input.take();
            return self.answer(Some(t));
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
                } else if popup {
                    self.pop_dismissed = true;
                } else if self.busy.is_some() {
                    self.interrupt();
                }
            }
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
                let expand = self.entries.iter().any(|e| e.kind == Kind::Group && !e.expanded);
                for e in self.entries.iter_mut().filter(|e| e.kind == Kind::Group) {
                    e.expanded = expand;
                    e.ver += 1;
                }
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
    }

    fn paste(&mut self, s: String) {
        let s = s.replace("\r\n", "\n").replace('\r', "\n");
        if let Some(p) = self.picker.as_mut() {
            p.filter.push_str(s.trim());
            return;
        }
        self.input.insert(&s);
    }

    // ------------------------------------------------------------ drawing

    fn draw(&mut self, f: &mut Frame) {
        let area = f.area();
        term::WIDTH.store(area.width.saturating_sub(2) as usize, Ordering::Relaxed);
        let width = area.width;
        let (input_lines, cursor) = self.input_view(width);
        let input_h = (input_lines.len() as u16).clamp(1, 10);
        let bottom = 1 + 1 + input_h + 1; // activity + border + input + status
        let trans = Rect { x: 0, y: 0, width, height: area.height.saturating_sub(bottom) };
        let activity = Rect { x: 0, y: trans.height, width, height: 1 };
        let border = Rect { x: 0, y: trans.height + 1, width, height: 1 };
        let input = Rect { x: 0, y: trans.height + 2, width, height: input_h };
        let status = Rect { x: 0, y: area.height.saturating_sub(1), width, height: 1 };

        self.draw_transcript(f, trans);
        self.draw_activity(f, activity);

        // input border with title
        let title = match &self.prompt {
            Some((t, ..)) => format!(" {t} "),
            None if self.ask.is_some() => " type instructions to deny with feedback ".into(),
            None => String::new(),
        };
        let bcolor = if self.prompt.is_some() || self.ask.is_some() { Color::Yellow } else { Color::DarkGray };
        f.render_widget(
            Block::default().borders(Borders::TOP).border_style(Style::default().fg(bcolor)).title(Span::styled(title, Style::default().fg(Color::Yellow))),
            border,
        );
        let skip = (cursor.0 as u16 + 1).saturating_sub(input_h) as usize;
        let shown: Vec<Line> = input_lines.into_iter().skip(skip).collect();
        f.render_widget(Paragraph::new(shown), input);
        if self.picker.is_none() {
            f.set_cursor_position((input.x + cursor.1 as u16, input.y + (cursor.0 - skip) as u16));
        }
        self.draw_status(f, status);

        // popups over the bottom of the transcript
        if let Some(p) = &self.picker {
            draw_picker(f, p, trans);
        } else {
            let comps = self.completions();
            if !comps.is_empty() {
                let sel = self.pop_sel.min(comps.len() - 1);
                let h = (comps.len() as u16).min(10);
                let r = Rect { x: 0, y: trans.height.saturating_sub(h + 1), width, height: (h + 1).min(trans.height) };
                f.render_widget(Clear, r);
                let first = sel.saturating_sub(h as usize - 1);
                let mut lines = vec![Line::from(Span::styled("─".repeat(width as usize), Style::default().fg(Color::DarkGray)))];
                for (i, c) in comps.iter().enumerate().skip(first).take(h as usize) {
                    let st = if i == sel { Style::default().fg(Color::Black).bg(Color::Cyan) } else { Style::default() };
                    lines.push(Line::from(vec![
                        Span::styled(format!(" {:<12}", c.label), st.add_modifier(Modifier::BOLD)),
                        Span::styled(format!(" {}", c.desc), if i == sel { st } else { Style::default().fg(Color::DarkGray) }),
                    ]));
                }
                f.render_widget(Paragraph::new(lines), r);
            }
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
            f.render_widget(Paragraph::new(Span::styled(msg, Style::default().fg(Color::Black).bg(Color::DarkGray))), r);
        }
    }

    fn draw_activity(&self, f: &mut Frame, area: Rect) {
        let dim = Style::default().fg(Color::DarkGray);
        let line = if let Some((always, _)) = &self.ask {
            let k = Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD);
            Line::from(vec![
                Span::styled(" Allow? ", k),
                Span::styled("[y]", k),
                Span::raw(" yes  "),
                Span::styled("[a]", k),
                Span::raw(format!(" {always}  ")),
                Span::styled("[n]", k),
                Span::raw(" no"),
            ])
        } else if let Some((label, t0)) = &self.busy {
            let frame = SPIN[(self.started.elapsed().as_millis() / 90) as usize % SPIN.len()];
            let mut spans = vec![
                Span::styled(format!(" {frame} "), Style::default().fg(Color::Magenta)),
                Span::styled(format!("{label}… "), Style::default().fg(Color::Magenta)),
                Span::styled(format!("{}s · esc to interrupt", t0.elapsed().as_secs()), dim),
            ];
            if self.queued > 0 {
                spans.push(Span::styled(format!(" · {} queued", self.queued), Style::default().fg(Color::Cyan)));
            }
            Line::from(spans)
        } else if let Some((msg, _)) = &self.flash {
            Line::from(Span::styled(format!(" ✓ {msg} to the clipboard"), Style::default().fg(Color::Green)))
        } else if self.ctrl_c {
            Line::from(Span::styled(" press ctrl+c again to quit", Style::default().fg(Color::Yellow)))
        } else {
            Line::from(Span::styled(" / commands · @ files · ! shell · shift+tab mode · ctrl+t effort · ctrl+o tools", dim))
        };
        f.render_widget(Paragraph::new(line), area);
    }

    fn draw_status(&self, f: &mut Frame, area: Rect) {
        let s = &self.status;
        let mode = Mode::from_u8(self.mode.load(Ordering::Relaxed));
        let mcolor = match mode {
            Mode::Ask => Color::DarkGray,
            Mode::Edits => Color::Yellow,
            Mode::Yolo => Color::Red,
        };
        let mut left = vec![
            Span::styled(format!(" {} ", s.spec), Style::default().fg(Color::Cyan)),
            Span::styled(
                format!("· {} effort ", EFFORTS[(self.effort.load(Ordering::Relaxed) as usize).min(EFFORTS.len() - 1)]),
                Style::default().fg(Color::Magenta),
            ),
            Span::styled(format!("· {} mode ", mode.name()), Style::default().fg(mcolor)),
        ];
        if !s.key_ok {
            left.push(Span::styled("· no API key: /login ", Style::default().fg(Color::Red)));
        }
        let pct = if s.window > 0 { s.ctx as f64 * 100.0 / s.window as f64 } else { 0.0 };
        let mut right = format!("ctx {}/{} {:.0}%", crate::agent::fmt_tokens(s.ctx), crate::agent::fmt_tokens(s.window), pct);
        if s.cost > 0.0 {
            right.push_str(&format!(" · {}", crate::agent::fmt_cost(s.cost)));
        } else if !s.cost_note.is_empty() {
            right.push_str(&format!(" · {}", s.cost_note));
        }
        right.push(' ');
        let lw: usize = left.iter().map(|sp| sp.content.chars().count()).sum();
        let pad = (area.width as usize).saturating_sub(lw + right.chars().count());
        let ccolor = if pct > 70.0 { Color::Yellow } else { Color::DarkGray };
        left.push(Span::raw(" ".repeat(pad)));
        left.push(Span::styled(right, Style::default().fg(ccolor)));
        f.render_widget(Paragraph::new(Line::from(left)), area);
    }

    /// Wrapped input lines plus the cursor's (row, col).
    fn input_view(&self, width: u16) -> (Vec<Line<'static>>, (usize, usize)) {
        let secret = matches!(self.prompt, Some((_, true, _)));
        let w = (width as usize).max(8);
        let cur_char = self.input.buf[..self.input.cur].chars().count();
        let prompt_style = Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD);
        let mut lines: Vec<Vec<Span<'static>>> = vec![vec![Span::styled("› ", prompt_style)]];
        let mut row_text = String::new();
        let (mut row, mut col) = (0usize, 2usize);
        let mut cursor = (0, 2);
        let flush = |lines: &mut Vec<Vec<Span<'static>>>, t: &mut String| {
            if !t.is_empty() {
                lines.last_mut().unwrap().push(Span::raw(std::mem::take(t)));
            }
        };
        for (i, c) in self.input.buf.chars().enumerate() {
            if i == cur_char {
                cursor = (row, col);
            }
            if c == '\n' {
                flush(&mut lines, &mut row_text);
                lines.push(vec![Span::raw("  ")]);
                row += 1;
                col = 2;
                continue;
            }
            let shown = if secret { '•' } else { c };
            let cw = shown.width().unwrap_or(0);
            if col + cw > w {
                flush(&mut lines, &mut row_text);
                lines.push(vec![Span::raw("  ")]);
                row += 1;
                col = 2;
                if i == cur_char {
                    cursor = (row, col);
                }
            }
            row_text.push(shown);
            col += cw;
        }
        flush(&mut lines, &mut row_text);
        if cur_char >= self.input.buf.chars().count() {
            cursor = if col >= w { (row + 1, 2) } else { (row, col) };
            if col >= w {
                lines.push(vec![Span::raw("  ")]);
            }
        }
        if self.input.buf.is_empty() && self.prompt.is_none() && self.ask.is_none() {
            lines[0].push(Span::styled("ask anything, or / for commands", Style::default().fg(Color::DarkGray)));
        }
        (lines.into_iter().map(Line::from).collect(), cursor)
    }
}

fn draw_picker(f: &mut Frame, p: &Picker, area: Rect) {
    let vis = p.visible();
    let h = (vis.len() as u16 + 3).clamp(4, area.height.min(18));
    let r = Rect { x: 1, y: area.height.saturating_sub(h), width: area.width.saturating_sub(2), height: h };
    f.render_widget(Clear, r);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan))
        .title(Span::styled(format!(" {} ", p.title), Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)))
        .title_bottom(Span::styled(" ↑↓ move · enter select · esc close ", Style::default().fg(Color::DarkGray)));
    let inner = block.inner(r);
    f.render_widget(block, r);
    let mut lines = vec![Line::from(vec![
        Span::styled("filter: ", Style::default().fg(Color::DarkGray)),
        Span::raw(p.filter.clone()),
        Span::styled("▏", Style::default().fg(Color::Cyan)),
    ])];
    let rows = inner.height.saturating_sub(1) as usize;
    let sel = p.sel.min(vis.len().saturating_sub(1));
    let first = sel.saturating_sub(rows.saturating_sub(1));
    for (n, &i) in vis.iter().enumerate().skip(first).take(rows) {
        let st = if n == sel { Style::default().fg(Color::Black).bg(Color::Cyan) } else { Style::default() };
        let label: String = p.items[i].0.chars().take(inner.width as usize).collect();
        lines.push(Line::from(Span::styled(format!("{label:<width$}", width = inner.width as usize), st)));
    }
    if vis.is_empty() {
        lines.push(Line::from(Span::styled("(no matches)", Style::default().fg(Color::DarkGray))));
    }
    f.render_widget(Paragraph::new(lines), inner);
}

fn restore() {
    let _ = execute!(std::io::stdout(), PopKeyboardEnhancementFlags);
    let _ = ct::disable_raw_mode();
    let _ = execute!(std::io::stdout(), DisableBracketedPaste, DisableMouseCapture, LeaveAlternateScreen, ratatui::crossterm::cursor::Show);
}

/// Run the UI until the user quits. `rx` carries agent events; lines the user
/// submits go to `cmd_tx`.
pub fn run(rx: Receiver<Ev>, cmd_tx: Sender<String>, mode: Arc<AtomicU8>, effort: Arc<AtomicU8>, cwd: PathBuf) -> std::io::Result<()> {
    ct::enable_raw_mode()?;
    let mut stdout = std::io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture, EnableBracketedPaste)?;
    // Lets terminals that speak the kitty keyboard protocol (kitty, WezTerm, Ghostty, foot,
    // iTerm2, Alacritty…) report shift+enter distinctly; others ignore it.
    let _ = execute!(stdout, PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES));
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
    };
    let mut dirty = true;
    let mut last_draw = Instant::now();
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
            if app.repaint {
                app.repaint = false;
                terminal.clear()?;
                dirty = true;
            }
            if dirty {
                terminal.draw(|f| app.draw(f))?;
                last_draw = Instant::now();
                dirty = false;
            }
            if event::poll(Duration::from_millis(30))? {
                loop {
                    match event::read()? {
                        Event::Key(k) if k.kind != KeyEventKind::Release => app.on_key(k),
                        Event::Paste(s) => app.paste(s),
                        Event::Mouse(m) => app.on_mouse(m),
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

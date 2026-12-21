//! The code editor in the side panel: a file in the notebook's vim, with
//! syntax highlighting, code-aware indentation and auto-pairing, and ink.
//!
//! Ink on code lives in *code coordinates*, so it stays on the code it marks
//! however the panel scrolls or the text is sized: x = PAD + display column ×
//! cell width, y = line × LH, at a font size of FONT (the panel scales the
//! lot by the human's text size). When lines are added or removed, the ink
//! below moves with its lines.
//!
//! The agent works in lines and columns (1-based, as the gutter shows them):
//! it edits by exact replacement, marks code with shapes anchored to lines and
//! columns, and is told where the human's ink lies in the same terms.

use std::{
    cell::RefCell,
    hash::{Hash, Hasher},
    path::{Path, PathBuf},
    rc::Rc,
    time::{Instant, SystemTime},
};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use syntect::{
    highlighting::{FontStyle, HighlightIterator, HighlightState, Highlighter},
    parsing::{ParseState, ScopeStack, SyntaxReference},
};

use crate::{
    diff,
    ink::{History, Stroke},
    markdown,
    ops::{Note, Ops},
    vim::{Editor, Key, Mode, Outcome},
};

/// Code font size and line height at text size 100%.
pub const FONT: f32 = 13.5;
pub const LH: f32 = 21.0;
/// Room left of column 1 (agent brackets and the human's margin marks go here).
pub const PAD: f32 = 18.0;
const TAB: usize = 4;
/// Files bigger than this are not opened.
const MAX_BYTES: u64 = 2 << 20;

/// What the notebook keeps of an open file across restarts.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Saved {
    pub path: PathBuf,
    /// The buffer, when it has changes not yet on disk, and the disk text they started from (hash):
    /// if the file changed on disk since, the disk wins.
    #[serde(default)]
    pub unsaved: Option<String>,
    #[serde(default)]
    pub disk_hash: u64,
    pub ink: Vec<Stroke>,
    #[serde(default)]
    pub notes: Vec<Note>,
    pub row: usize,
    pub col: usize,
    pub scroll: f32,
    pub open: bool,
    #[serde(default)]
    pub seen_ink: Vec<u64>,
    #[serde(default)]
    pub told: u64,
}

#[derive(Clone, Debug)]
pub struct Token {
    pub text: String,
    pub color: u32,
    pub bold: bool,
    pub italic: bool,
}

struct HlLine {
    hash: u64,
    parse: ParseState,
    hl: HighlightState,
    tokens: Rc<Vec<Token>>,
}

pub struct Doc {
    pub path: PathBuf,
    pub editor: Editor,
    /// The syntect syntax name ("Rust", "Python", "Plain Text").
    pub syntax: String,
    trailing_newline: bool,
    saved_hash: u64,
    mtime: Option<SystemTime>,
    /// The human's and the agent's ink, and the agent's notes, in code coordinates.
    pub ink: Vec<Stroke>,
    pub notes: Vec<Note>,
    pub history: History,
    /// Top of the view (code px) and the horizontal scroll (code px).
    pub scroll: f32,
    pub scroll_x: f32,
    /// Lines the agent just changed (first, end exclusive), shown briefly.
    pub flash: Vec<(usize, usize, Instant)>,
    /// Ink the agent has been told about, and the text it last saw (hash).
    pub seen_ink: Vec<u64>,
    pub sent_ink: Option<Vec<Stroke>>,
    pub told: u64,
    /// When the text last changed (autosave waits for a pause).
    pub changed_at: Option<Instant>,
    text_hash: u64,
    hl: RefCell<(bool, String, Vec<HlLine>)>,
}

fn hash_of<T: Hash + ?Sized>(t: &T) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    t.hash(&mut h);
    h.finish()
}

pub fn expand_home(path: &str) -> PathBuf {
    match path.strip_prefix("~/") {
        Some(rest) => PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(rest),
        None => PathBuf::from(path),
    }
}

fn syntax_for(path: &Path, first_line: &str) -> &'static SyntaxReference {
    let set = markdown::syntaxes();
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let token = match ext {
        "ts" | "tsx" | "mts" | "cts" | "jsx" | "mjs" | "cjs" => "js",
        "zsh" | "fish" => "sh",
        "h" | "hpp" | "cc" | "cxx" => "cpp",
        "toml" | "ini" | "cfg" | "conf" => "ini",
        other => other,
    };
    set.find_syntax_by_extension(token)
        .or_else(|| set.find_syntax_by_extension(name))
        .or_else(|| match name {
            "Makefile" | "makefile" | "GNUmakefile" => set.find_syntax_by_name("Makefile"),
            "Dockerfile" => set.find_syntax_by_name("Bourne Again Shell (bash)"),
            _ => None,
        })
        .or_else(|| set.find_syntax_by_first_line(first_line))
        .unwrap_or_else(|| set.find_syntax_plain_text())
}

/// The indent a file uses: a tab, or the smallest space indent seen (2 or 4).
fn detect_indent(lines: &[Vec<char>], syntax: &str) -> String {
    let (mut tabs, mut two, mut four) = (0, 0, 0);
    for line in lines.iter().take(400) {
        let spaces = line.iter().take_while(|c| **c == ' ').count();
        if line.first() == Some(&'\t') {
            tabs += 1;
        } else if spaces > 0 && line.get(spaces).is_some_and(|c| !c.is_whitespace()) {
            if spaces % 4 == 0 {
                four += 1;
            } else if spaces % 2 == 0 {
                two += 1;
            }
        }
    }
    if tabs > two + four {
        return "\t".into();
    }
    if two > 0 {
        return "  ".into();
    }
    if four > 0 {
        return "    ".into();
    }
    let two_default = ["JavaScript", "JSON", "YAML", "HTML", "CSS", "Ruby", "Lua"];
    if syntax == "Go" || syntax == "Makefile" {
        "\t".into()
    } else if two_default.iter().any(|s| syntax.starts_with(s)) {
        "  ".into()
    } else {
        "    ".into()
    }
}

/// Display column of every char boundary in a line (tabs to the next stop of 4, wide chars count 2).
pub fn display_cols(line: &[char]) -> Vec<usize> {
    let mut cols = Vec::with_capacity(line.len() + 1);
    let mut at = 0;
    cols.push(0);
    for &c in line {
        at += if c == '\t' { TAB - at % TAB } else { unicode_width::UnicodeWidthChar::width(c).unwrap_or(0).max(1) };
        cols.push(at);
    }
    cols
}

fn closer(c: char) -> Option<char> {
    match c {
        '(' => Some(')'),
        '[' => Some(']'),
        '{' => Some('}'),
        _ => None,
    }
}

impl Doc {
    /// Open a file (a missing one starts empty and is created on save).
    pub fn open(path: &Path) -> Result<Self, String> {
        let path = if path.is_absolute() { path.to_path_buf() } else { std::env::current_dir().unwrap_or_default().join(path) };
        let (text, mtime) = match std::fs::metadata(&path) {
            Ok(m) if m.is_dir() => return Err(format!("{} is a directory", path.display())),
            Ok(m) if m.len() > MAX_BYTES => return Err(format!("{} is too big to open here", path.display())),
            Ok(m) => {
                let bytes = std::fs::read(&path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
                if bytes.contains(&0) {
                    return Err(format!("{} looks like a binary file", path.display()));
                }
                (String::from_utf8_lossy(&bytes).into_owned(), m.modified().ok())
            }
            Err(_) => (String::new(), None),
        };
        Ok(Self::with_text(path, &text, mtime))
    }

    fn with_text(path: PathBuf, text: &str, mtime: Option<SystemTime>) -> Self {
        let trailing_newline = text.ends_with('\n') || text.is_empty();
        let body = text.strip_suffix('\n').unwrap_or(text).replace("\r\n", "\n");
        let mut editor = Editor::new();
        editor.set_text(&body);
        editor.mode = Mode::Normal;
        editor.code = true;
        let first = body.lines().next().unwrap_or("");
        let syntax = syntax_for(&path, first).name.clone();
        editor.indent_unit = detect_indent(&editor.lines, &syntax);
        let saved_hash = hash_of(&body);
        Self {
            path,
            editor,
            syntax,
            trailing_newline,
            saved_hash,
            mtime,
            ink: Vec::new(),
            notes: Vec::new(),
            history: History::default(),
            scroll: 0.0,
            scroll_x: 0.0,
            flash: Vec::new(),
            seen_ink: Vec::new(),
            sent_ink: None,
            told: 0,
            changed_at: None,
            text_hash: saved_hash,
            hl: RefCell::new((false, String::new(), Vec::new())),
        }
    }

    pub fn restore(saved: &Saved) -> Result<Self, String> {
        let mut doc = Self::open(&saved.path)?;
        if let Some(text) = saved.unsaved.as_ref().filter(|_| saved.disk_hash == doc.saved_hash) {
            doc.editor.set_text(text);
            doc.text_hash = hash_of(text);
        }
        doc.ink = saved.ink.clone();
        doc.notes = saved.notes.clone();
        doc.editor.row = saved.row.min(doc.editor.lines.len() - 1);
        doc.editor.col = saved.col;
        doc.scroll = saved.scroll;
        doc.seen_ink = saved.seen_ink.clone();
        doc.told = saved.told;
        Ok(doc)
    }

    pub fn saved(&self, open: bool) -> Saved {
        Saved {
            path: self.path.clone(),
            unsaved: self.dirty().then(|| self.editor.text()),
            disk_hash: self.saved_hash,
            ink: self.ink.clone(),
            notes: self.notes.clone(),
            row: self.editor.row,
            col: self.editor.col,
            scroll: self.scroll,
            open,
            seen_ink: self.seen_ink.clone(),
            told: self.told,
        }
    }

    pub fn name(&self) -> String {
        self.path.file_name().map_or_else(|| self.path.display().to_string(), |n| n.to_string_lossy().into_owned())
    }

    pub fn text_hash(&self) -> u64 {
        self.text_hash
    }

    pub fn dirty(&self) -> bool {
        self.text_hash != self.saved_hash
    }

    pub fn save(&mut self) -> Result<(), String> {
        let mut text = self.editor.text();
        let hash = hash_of(&text);
        if self.trailing_newline {
            text.push('\n');
        }
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        }
        std::fs::write(&self.path, text).map_err(|e| format!("cannot write {}: {e}", self.path.display()))?;
        self.saved_hash = hash;
        self.mtime = std::fs::metadata(&self.path).and_then(|m| m.modified()).ok();
        self.changed_at = None;
        Ok(())
    }

    /// The file changed on disk (another program, the agent's own tools): take it if we have no unsaved changes.
    /// Returns a message for the human when something happened.
    pub fn check_disk(&mut self) -> Option<String> {
        let mtime = std::fs::metadata(&self.path).and_then(|m| m.modified()).ok()?;
        if Some(mtime) == self.mtime {
            return None;
        }
        self.mtime = Some(mtime);
        let text = std::fs::read_to_string(&self.path).ok()?;
        let body = text.strip_suffix('\n').unwrap_or(&text).replace("\r\n", "\n");
        let hash = hash_of(&body);
        if hash == self.text_hash {
            self.saved_hash = hash;
            return None;
        }
        if self.dirty() {
            return Some(format!("{} changed on disk; :e! takes that version, :w keeps yours", self.name()));
        }
        let before: Vec<String> = self.editor.lines.iter().map(|l| l.iter().collect()).collect();
        self.replace_all(&body);
        self.saved_hash = hash;
        self.changed_at = None;
        let after: Vec<&str> = body.split('\n').collect();
        if let Some((a, b)) = changed_span(&before, &after) {
            self.flash.push((a, b, Instant::now()));
        }
        Some(format!("{} reloaded from disk", self.name()))
    }

    /// Take a new text as one undoable change, keeping the cursor near where it was.
    fn replace_all(&mut self, text: &str) {
        let before: Vec<String> = self.editor.lines.iter().map(|l| l.iter().collect()).collect();
        let after: Vec<&str> = text.split('\n').collect();
        if let Some((a, b_old, b_new)) = changed_lines(&before, &after) {
            let _ = a;
            self.shift_ink(b_old, b_new as isize - b_old as isize);
        }
        self.editor.snapshot();
        let (row, col) = (self.editor.row, self.editor.col);
        self.editor.lines = after.iter().map(|l| l.chars().collect()).collect();
        self.editor.row = row.min(self.editor.lines.len() - 1);
        self.editor.col = col.min(self.editor.lines[self.editor.row].len().saturating_sub(1));
        self.text_hash = hash_of(text);
    }

    /// After the text may have changed: track it, and move ink with its lines.
    /// `before` is (line count, cursor row) from before the change.
    pub fn after_change(&mut self, before: (usize, usize)) -> bool {
        let text = self.editor.text();
        let hash = hash_of(&text);
        if hash == self.text_hash {
            return false;
        }
        self.text_hash = hash;
        self.changed_at = Some(Instant::now());
        let delta = self.editor.lines.len() as isize - before.0 as isize;
        if delta != 0 {
            // Lines appeared or went at the cursor: everything below its line moves.
            let at = before.1.min(self.editor.row);
            let from = if delta > 0 { at + 1 } else { at + delta.unsigned_abs() };
            self.shift_ink(from, delta);
        }
        true
    }

    /// Move ink (and notes) that starts at or below line `from` by `delta` lines (ink on
    /// lines that went away stays where it is).
    fn shift_ink(&mut self, from: usize, delta: isize) {
        if delta == 0 {
            return;
        }
        let top = from as f32 * LH - 2.0;
        let dy = delta as f32 * LH;
        for s in &mut self.ink {
            let (_, b) = s.shape();
            if b[1] >= top {
                for p in &mut s.samples {
                    p.y += dy;
                }
            }
        }
        for n in &mut self.notes {
            if n.y >= top {
                n.y += dy;
            }
        }
        for f in &mut self.flash {
            if f.0 >= from {
                f.0 = (f.0 as isize + delta).max(0) as usize;
                f.1 = (f.1 as isize + delta).max(0) as usize;
            }
        }
    }

    // ------------------------------------------------------------- keys

    /// A key while the editor has the keyboard: code-aware insert mode, vim for the rest.
    pub fn key(&mut self, key: &Key) -> Outcome {
        let before = (self.editor.lines.len(), self.editor.row);
        let outcome = if self.editor.mode == Mode::Insert && !key.ctrl && !key.alt {
            if self.smart_insert(key) { Outcome::None } else { self.editor.handle(key) }
        } else if self.editor.mode == Mode::Normal && !key.ctrl && self.editor.pending_keys().is_empty() && matches!(key.ch.as_deref(), Some("o" | "O")) {
            self.open_line(key.ch.as_deref() == Some("O"));
            Outcome::None
        } else {
            self.editor.handle(key)
        };
        self.after_change(before);
        outcome
    }

    fn unit(&self) -> String {
        self.editor.indent_unit.clone()
    }

    fn unit_width(&self) -> usize {
        if self.editor.indent_unit == "\t" { 1 } else { self.editor.indent_unit.len() }
    }

    /// Whether a line (before the cursor) opens a block: ends in an opener, or `:` in Python.
    fn opens_block(&self, before: &[char]) -> bool {
        let last = before.iter().rev().find(|c| !c.is_whitespace()).copied();
        match last {
            Some('(' | '[' | '{') => true,
            Some(':') => self.syntax == "Python",
            _ => false,
        }
    }

    /// `o` / `O`, one level deeper after a line that opens a block.
    fn open_line(&mut self, above: bool) {
        let e = &mut self.editor;
        e.snapshot();
        let mut indent: String = e.indent_of(e.row).into_iter().collect();
        let line = e.lines[e.row].clone();
        if !above && self.opens_block(&line) {
            indent.push_str(&self.unit());
        }
        let e = &mut self.editor;
        let at = if above { e.row } else { e.row + 1 };
        e.lines.insert(at, indent.chars().collect());
        e.row = at;
        e.col = indent.chars().count();
        e.mode = Mode::Insert;
    }

    /// Code-aware typing in insert mode. Returns false to let vim handle the key.
    fn smart_insert(&mut self, key: &Key) -> bool {
        let (row, col) = (self.editor.row, self.editor.col);
        let line = self.editor.lines[row].clone();
        let prev = col.checked_sub(1).and_then(|i| line.get(i)).copied();
        let next = line.get(col).copied();
        let only_space_before = line[..col].iter().all(|c| c.is_whitespace());
        match key.key.as_str() {
            "enter" => {
                let indent: String = self.editor.indent_of(row).into_iter().take(col).collect();
                let deeper = self.opens_block(&line[..col]);
                let between = prev.and_then(closer).is_some_and(|c| line[col..].iter().find(|c| !c.is_whitespace()) == Some(&c));
                // Drop trailing spaces left before the break and leading spaces carried after it.
                let rest: Vec<char> = line[col..].iter().copied().skip_while(|c| *c == ' ').collect();
                let mut head: Vec<char> = line[..col].to_vec();
                while head.last() == Some(&' ') && head.len() > indent.chars().count() {
                    head.pop();
                }
                let inner = if deeper { format!("{indent}{}", self.editor.indent_unit) } else { indent.clone() };
                let e = &mut self.editor;
                e.lines[row] = head;
                let mut new_line: Vec<char> = inner.chars().collect();
                let cursor = new_line.len();
                if between {
                    e.lines.insert(row + 1, new_line);
                    let mut closing: Vec<char> = indent.chars().collect();
                    closing.extend(rest);
                    e.lines.insert(row + 2, closing);
                } else {
                    new_line.extend(rest);
                    e.lines.insert(row + 1, new_line);
                }
                e.row = row + 1;
                e.col = cursor;
                true
            }
            "tab" => {
                let unit = self.unit();
                let text = if unit == "\t" {
                    unit
                } else {
                    let at = display_cols(&line[..col]).last().copied().unwrap_or(0);
                    " ".repeat(unit.len() - at % unit.len())
                };
                self.insert(&text);
                true
            }
            "backspace" => {
                // Between an empty pair: both go.
                if let (Some(p), Some(n)) = (prev, next) {
                    if closer(p) == Some(n) || (matches!(p, '"' | '\'' | '`') && p == n) {
                        let e = &mut self.editor;
                        e.lines[row].drain(col - 1..=col);
                        e.col -= 1;
                        return true;
                    }
                }
                // In the indentation: back to the previous indent stop.
                if col > 0 && only_space_before && self.unit() != "\t" {
                    let w = self.unit_width();
                    let n = match col % w {
                        0 => w,
                        r => r,
                    };
                    let e = &mut self.editor;
                    e.lines[row].drain(col - n..col);
                    e.col -= n;
                    return true;
                }
                false
            }
            _ => {
                let Some(ch) = key.ch.as_deref().filter(|c| c.chars().count() == 1) else { return false };
                let c = ch.chars().next().unwrap();
                match c {
                    ')' | ']' | '}' => {
                        if next == Some(c) {
                            self.editor.col += 1; // type over the closer we put there
                            return true;
                        }
                        if only_space_before && col > 0 {
                            // A closer on its own line lines up with its opener's line.
                            let w = self.unit_width().min(col);
                            let e = &mut self.editor;
                            e.lines[row].drain(col - w..col);
                            e.col -= w;
                        }
                        self.insert(ch);
                        true
                    }
                    '(' | '[' | '{' => {
                        let free = next.is_none_or(|n| n.is_whitespace() || ")]},;:".contains(n));
                        if free {
                            self.insert(ch);
                            self.editor.lines[row].insert(self.editor.col, closer(c).unwrap());
                            true
                        } else {
                            false
                        }
                    }
                    '"' | '\'' | '`' => {
                        if next == Some(c) {
                            self.editor.col += 1;
                            return true;
                        }
                        let word_before = prev.is_some_and(|p| p.is_alphanumeric() || p == '_');
                        let free = next.is_none_or(|n| n.is_whitespace() || ")]},;:".contains(n));
                        if free && !word_before {
                            self.insert(ch);
                            self.editor.lines[row].insert(self.editor.col, c);
                            true
                        } else {
                            false
                        }
                    }
                    _ => false,
                }
            }
        }
    }

    fn insert(&mut self, text: &str) {
        let e = &mut self.editor;
        for c in text.chars() {
            e.lines[e.row].insert(e.col, c);
            e.col += 1;
        }
    }

    // ------------------------------------------------------------- view

    /// Keep the cursor in view (`view_h`, `view_w` in code px).
    pub fn reveal(&mut self, view_h: f32, view_w: f32, cell: f32) {
        let y = self.editor.row as f32 * LH;
        let margin = (3.0 * LH).min(view_h / 3.0);
        if y < self.scroll + margin {
            self.scroll = (y - margin).max(0.0);
        } else if y + LH > self.scroll + view_h - margin {
            self.scroll = y + LH - view_h + margin;
        }
        let x = PAD + self.col_x(self.editor.row, self.editor.col, cell);
        if x < self.scroll_x + PAD + cell * 4.0 {
            self.scroll_x = (x - PAD - cell * 4.0).max(0.0);
        } else if x > self.scroll_x + view_w - cell * 6.0 {
            self.scroll_x = x - view_w + cell * 6.0;
        }
        self.clamp_scroll(view_h);
    }

    pub fn clamp_scroll(&mut self, view_h: f32) {
        let max = (self.editor.lines.len() as f32 * LH - view_h * 0.5).max(0.0);
        self.scroll = self.scroll.clamp(0.0, max);
        self.scroll_x = self.scroll_x.max(0.0);
    }

    /// x of a char boundary from column 1 (code px, without PAD).
    pub fn col_x(&self, row: usize, col: usize, cell: f32) -> f32 {
        let line = &self.editor.lines[row.min(self.editor.lines.len() - 1)];
        let cols = display_cols(line);
        let c = cols.get(col).copied().unwrap_or_else(|| cols.last().copied().unwrap_or(0) + (col - line.len()));
        c as f32 * cell
    }

    /// Where an agent note sits: where it was put, unless the text of its line has
    /// grown under it since, in which case just past that text (and back home when
    /// the text shrinks again).
    pub fn note_x(&self, note: &Note, cell: f32) -> f32 {
        let row = (note.y / LH).floor().max(0.0) as usize;
        let Some(line) = self.editor.lines.get(row) else { return note.x };
        let len = line.iter().rposition(|c| !c.is_whitespace()).map_or(0, |i| i + 1);
        if len == 0 {
            return note.x;
        }
        note.x.max(PAD + self.col_x(row, len, cell) + cell * 2.0)
    }

    /// The char at a point (code px, PAD included) -> (row, col).
    pub fn hit(&self, x: f32, y: f32, cell: f32) -> (usize, usize) {
        let row = ((y / LH).floor().max(0.0) as usize).min(self.editor.lines.len() - 1);
        let cols = display_cols(&self.editor.lines[row]);
        let want = ((x - PAD) / cell).max(0.0);
        let len = self.editor.lines[row].len();
        let col = (0..len).find(|&i| want < (cols[i] + cols[i + 1]) as f32 / 2.0).unwrap_or(len);
        (row, col)
    }

    /// Highlighted tokens of lines `first..end` (highlighting resumes from the first line that changed).
    pub fn tokens(&self, first: usize, end: usize) -> Vec<Rc<Vec<Token>>> {
        let set = markdown::syntaxes();
        let dark = crate::theme::dark();
        let mut cache = self.hl.borrow_mut();
        if cache.0 != dark || cache.1 != self.syntax {
            *cache = (dark, self.syntax.clone(), Vec::new());
        }
        let lines = &self.editor.lines;
        let end = end.min(lines.len());
        // Keep what still matches, line by line from the top.
        let valid = cache.2.iter().zip(lines.iter()).take_while(|(h, l)| h.hash == hash_of(*l)).count();
        cache.2.truncate(valid);
        let theme = markdown::theme();
        let highlighter = Highlighter::new(theme);
        let syntax = set.find_syntax_by_name(&self.syntax).unwrap_or_else(|| set.find_syntax_plain_text());
        while cache.2.len() < end {
            let i = cache.2.len();
            let (mut parse, mut hl) = match cache.2.last() {
                Some(prev) => (prev.parse.clone(), prev.hl.clone()),
                None => (ParseState::new(syntax), HighlightState::new(&highlighter, ScopeStack::new())),
            };
            let text: String = lines[i].iter().collect::<String>() + "\n";
            let tokens = match parse.parse_line(&text, set) {
                Ok(ops) => HighlightIterator::new(&mut hl, &ops, &text, &highlighter)
                    .map(|(style, t)| Token {
                        text: t.trim_end_matches('\n').to_owned(),
                        color: ((style.foreground.r as u32) << 16) | ((style.foreground.g as u32) << 8) | style.foreground.b as u32,
                        bold: style.font_style.contains(FontStyle::BOLD),
                        italic: style.font_style.contains(FontStyle::ITALIC),
                    })
                    .filter(|t| !t.text.is_empty())
                    .collect(),
                Err(_) => vec![Token { text: text.trim_end().to_owned(), color: crate::theme::pal().ink, bold: false, italic: false }],
            };
            cache.2.push(HlLine { hash: hash_of(&lines[i]), parse, hl, tokens: Rc::new(tokens) });
        }
        cache.2[first.min(end)..end].iter().map(|h| h.tokens.clone()).collect()
    }

    // ------------------------------------------------------------- the agent

    /// Lines `from..=to` (1-based), numbered like the gutter.
    pub fn numbered(&self, from: usize, to: usize) -> String {
        let n = self.editor.lines.len();
        let (from, to) = (from.max(1), to.min(n));
        let width = n.to_string().len();
        (from..=to)
            .map(|i| format!("{i:>width$}| {}", self.editor.lines[i - 1].iter().collect::<String>()))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Apply exact replacements, each matching once, as one undoable change. Returns the changed line spans.
    pub fn apply_edits(&mut self, edits: &[(String, String)]) -> Result<Vec<(usize, usize)>, String> {
        let mut text = self.editor.text();
        let mut spans = Vec::new();
        for (i, (old, new)) in edits.iter().enumerate() {
            if old.is_empty() {
                // An empty `old` appends at the end of the file.
                let start_line = text.matches('\n').count() + usize::from(!text.is_empty());
                if !text.is_empty() && !new.starts_with('\n') {
                    text.push('\n');
                }
                text.push_str(new);
                spans.push((start_line, start_line + new.matches('\n').count() + 1));
                continue;
            }
            let count = text.matches(old.as_str()).count();
            if count == 0 {
                return Err(format!("edit {}: the old text was not found in the file (it must match exactly, whitespace included)", i + 1));
            }
            if count > 1 {
                return Err(format!("edit {}: the old text matches {count} places; include more surrounding lines so it is unique", i + 1));
            }
            let at = text.find(old.as_str()).unwrap();
            let line = text[..at].matches('\n').count();
            text.replace_range(at..at + old.len(), new);
            spans.push((line, line + new.matches('\n').count() + 1));
        }
        self.replace_all(&text);
        self.changed_at = Some(Instant::now());
        for &(a, b) in &spans {
            self.flash.push((a, b, Instant::now()));
        }
        Ok(spans)
    }

    /// Code px of a (1-based) line and column; col None = the line's first non-blank.
    fn at(&self, line: usize, col: Option<usize>, cell: f32) -> (f32, f32) {
        let row = line.clamp(1, self.editor.lines.len()) - 1;
        let c = match col {
            Some(c) => c.max(1) - 1,
            None => self.editor.lines[row].iter().position(|c| !c.is_whitespace()).unwrap_or(0),
        };
        (PAD + self.col_x(row, c, cell), row as f32 * LH)
    }

    /// Code px of the end of a line's text (or of 1-based column `col`, inclusive).
    fn end_x(&self, line: usize, col: Option<usize>, cell: f32) -> f32 {
        let row = line.clamp(1, self.editor.lines.len()) - 1;
        let len = self.editor.lines[row].len();
        let c = col.map_or(len, |c| c.min(len.max(c)));
        PAD + self.col_x(row, c.max(1), cell)
    }

    /// The agent's marks, in lines and columns, as shapes in code px.
    pub fn marks(&self, marks: &[Value], cell: f32) -> Result<(Ops, usize), String> {
        let n = self.editor.lines.len();
        let mut draw = Vec::new();
        let mut first = usize::MAX;
        let num = |m: &Value, k: &str| m.get(k).and_then(Value::as_u64).map(|v| v as usize);
        for (i, m) in marks.iter().enumerate() {
            let kind = m.get("type").and_then(Value::as_str).unwrap_or("");
            let line = num(m, "line").or_else(|| m.get("from").and_then(|f| f.get(0)).and_then(Value::as_u64).map(|v| v as usize));
            let Some(line) = line else { return Err(format!("mark {}: needs a line", i + 1)) };
            if line == 0 || line > n {
                return Err(format!("mark {}: line {line} is outside the file (1-{n})", i + 1));
            }
            first = first.min(line);
            let end_line = num(m, "end_line").unwrap_or(line).clamp(line, n);
            let (col, end_col) = (num(m, "col"), num(m, "end_col"));
            let (x0, y0) = self.at(line, col, cell);
            let x1 = self.end_x(end_line, end_col, cell);
            let y1 = end_line as f32 * LH;
            match kind {
                "highlight" => {
                    for l in line..=end_line {
                        let (a, y) = self.at(l, if l == line { col } else { None }, cell);
                        let b = self.end_x(l, if l == end_line { end_col } else { None }, cell);
                        if b > a {
                            draw.push(json!({"type": "highlight", "x": a - 2.0, "y": y + 2.0, "w": b - a + 4.0, "h": LH - 4.0}));
                        }
                    }
                }
                "underline" => {
                    let x1 = self.end_x(line, end_col, cell);
                    draw.push(json!({"type": "line", "from": [x0, y0 + LH - 2.0], "to": [x1, y0 + LH - 2.0]}));
                }
                "circle" => {
                    let right = if end_line > line && end_col.is_none() {
                        (line..=end_line).map(|l| self.end_x(l, None, cell)).fold(x1, f32::max)
                    } else {
                        x1
                    };
                    let (cx, cy) = ((x0 + right) / 2.0, (y0 + y1) / 2.0);
                    draw.push(json!({"type": "ellipse", "cx": cx, "cy": cy, "rx": (right - x0) / 2.0 + 10.0, "ry": (y1 - y0) / 2.0 + 5.0}));
                }
                "box" => {
                    let right = (line..=end_line).map(|l| self.end_x(l, None, cell)).fold(x1, f32::max);
                    let left = (line..=end_line).map(|l| self.at(l, None, cell).0).fold(x0, f32::min);
                    draw.push(json!({"type": "rect", "x": left - 6.0, "y": y0 + 1.0, "w": right - left + 12.0, "h": y1 - y0 - 2.0}));
                }
                "bracket" => {
                    let x = PAD - 6.0;
                    draw.push(json!({"type": "polyline", "points": [[x + 5.0, y0 + 3.0], [x, y0 + 3.0], [x, y1 - 3.0], [x + 5.0, y1 - 3.0]]}));
                }
                "arrow" => {
                    let to = m.get("to").and_then(Value::as_array).ok_or(format!("mark {}: an arrow needs to: [line, col]", i + 1))?;
                    let tl = to.first().and_then(Value::as_u64).unwrap_or(line as u64) as usize;
                    let tc = to.get(1).and_then(Value::as_u64).map(|v| v as usize);
                    let fc = m.get("from").and_then(|f| f.get(1)).and_then(Value::as_u64).map(|v| v as usize).or(col);
                    let (ax, ay) = self.at(line, fc, cell);
                    let (bx, by) = self.at(tl.clamp(1, n), tc, cell);
                    draw.push(json!({"type": "arrow", "from": [ax, ay + LH / 2.0], "to": [bx, by + LH / 2.0]}));
                }
                "note" => {
                    let text = m.get("text").and_then(Value::as_str).unwrap_or("").to_owned();
                    let x = match col {
                        Some(_) => x0,
                        None => self.end_x(line, None, cell) + cell * 3.0,
                    };
                    draw.push(json!({"type": "text", "x": x, "y": y0 + 1.0, "text": text, "size": 15.0}));
                }
                other => return Err(format!("mark {}: unknown type {other:?} (highlight, underline, circle, box, bracket, arrow, note)", i + 1)),
            }
        }
        let ops: Ops = serde_json::from_value(json!({ "draw": draw })).map_err(|e| e.to_string())?;
        Ok((ops, first))
    }

    /// Where ink lies, in lines and columns (1-based).
    pub fn describe(&self, s: &Stroke, cell: f32) -> String {
        let (_, b) = s.shape();
        let n = self.editor.lines.len();
        let l0 = ((b[1] / LH).floor() as isize + 1).clamp(1, n as isize + 1);
        let l1 = ((b[3] / LH).ceil() as isize).clamp(l0, n as isize + 1);
        let c0 = (((b[0] - PAD) / cell).floor() as isize + 1).max(0);
        let c1 = (((b[2] - PAD) / cell).ceil() as isize).max(c0);
        let lines = if l0 == l1 { format!("line {l0}") } else { format!("lines {l0}-{l1}") };
        let cols = if c0 <= 0 { format!("from the margin to column {c1}") } else { format!("columns {c0}-{c1}") };
        format!("{lines}, {cols}")
    }

    /// Ink the agent hasn't seen: (added indices, erased ghosts).
    pub fn ink_changes(&self) -> diff::Diff {
        let seen: std::collections::HashSet<u64> = self.seen_ink.iter().copied().collect();
        let seen_strokes: Vec<Stroke> = self
            .sent_ink
            .clone()
            .unwrap_or_else(|| self.ink.iter().filter(|s| seen.contains(&s.id)).cloned().collect());
        diff::diff(&seen_strokes, &self.ink)
    }

    pub fn mark_seen(&mut self) {
        self.seen_ink = self.ink.iter().map(|s| s.id).collect();
        self.sent_ink = Some(self.ink.clone());
    }
}

/// The first changed line and the ends of the changed run, before and after (exclusive).
fn changed_lines(before: &[String], after: &[&str]) -> Option<(usize, usize, usize)> {
    let a = before.iter().zip(after.iter()).take_while(|(x, y)| x.as_str() == **y).count();
    if a == before.len() && a == after.len() {
        return None;
    }
    let tail = before[a..].iter().rev().zip(after[a..].iter().rev()).take_while(|(x, y)| x.as_str() == **y).count();
    Some((a, before.len() - tail, after.len() - tail))
}

fn changed_span(before: &[String], after: &[&str]) -> Option<(usize, usize)> {
    changed_lines(before, after).map(|(a, _, b)| (a, b.max(a + 1)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(text: &str, name: &str) -> Doc {
        Doc::with_text(PathBuf::from(name), text, None)
    }

    fn typed(d: &mut Doc, s: &str) {
        for c in s.chars() {
            let key = match c {
                '\n' => Key { key: "enter".into(), ..Default::default() },
                '\x08' => Key { key: "backspace".into(), ..Default::default() },
                '\x1b' => Key { key: "escape".into(), ..Default::default() },
                c => Key { key: c.to_string(), ch: Some(c.to_string()), ..Default::default() },
            };
            d.key(&key);
        }
    }

    #[test]
    fn indents_and_pairs() {
        let mut d = doc("", "a.rs");
        typed(&mut d, "ifn main() {\nlet x = (1, 2);");
        assert_eq!(d.editor.text(), "fn main() {\n    let x = (1, 2);\n}");
        let mut d = doc("", "a.py");
        typed(&mut d, "idef f(x):\nreturn [x]\n");
        assert_eq!(d.editor.text(), "def f(x):\n    return [x]\n    ");
        // Backspace in the indent goes back a level; between a pair, both go.
        typed(&mut d, "\x08(\x08");
        assert_eq!(d.editor.text(), "def f(x):\n    return [x]\n");
    }

    #[test]
    fn edits_and_marks() {
        let mut d = doc("a\nb\nc\n", "x.txt");
        assert!(d.apply_edits(&[("b".into(), "b1\nb2".into())]).is_ok());
        assert_eq!(d.editor.text(), "a\nb1\nb2\nc");
        assert!(d.apply_edits(&[("zzz".into(), "".into())]).is_err());
        let (ops, first) = d.marks(&[json!({"type": "highlight", "line": 2, "end_line": 3})], 8.0).unwrap();
        assert_eq!((ops.draw.len(), first), (2, 2));
        d.editor.mode = Mode::Normal;
        d.editor.row = 0;
        typed(&mut d, "/b2\n");
        assert_eq!((d.editor.row, d.editor.col), (2, 0));
    }

    #[test]
    fn tabs_display() {
        assert_eq!(display_cols(&['\t', 'a']), vec![0, 4, 5]);
    }
}

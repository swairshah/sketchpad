//! The book in the side panel: a PDF read beside the notebook, so the agent can follow along.
//!
//! Pages come straight from the source PDF at exactly the size they are shown (poppler's
//! `pdftoppm`, on a background thread, as papier's `pdf.rs` does), stacked in one column that
//! scrolls. The text layer is poppler's `pdftotext -bbox-layout`: every word with its box, in
//! reading order. The pen highlights: a stroke over printed text snaps to the words it crossed,
//! so a highlight is a run of words, kept as text the agent can read, not just ink.
//!
//! The reader also keeps what the human did: which page they were on, for how long, and what they
//! highlighted when. Each message tells the agent what changed since its last look, and its
//! `book_*` tools ask the rest (status, highlights by page or since the last turn, a page's text
//! or picture), turn pages, and mark a quote on the page for a while to point at it.
//!
//! Units: a page's own coordinates are PDF points from its top-left. The column is laid out in
//! *units*: every page is UNIT_W wide (its height in proportion), pages GAP apart, so scrolling
//! is kept in units and stays put however wide the panel is.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc, Condvar, Mutex,
        mpsc::{Receiver, Sender, channel},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use base64::Engine;
use gpui::{Bounds, PathBuilder, RenderImage, Window, fill, point, px, rgba, size};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::ui::Rect;

/// Every page is this many units wide in the column.
pub const UNIT_W: f32 = 600.0;
/// Units between pages.
const GAP: f32 = 18.0;
/// Window px around the column inside the panel.
pub const MARGIN: f32 = 14.0;
/// How long a mark the agent makes stays when it gives no time, and the longest it may ask for.
const MARK_SECS: f32 = 20.0;
const MARK_MAX: f32 = 600.0;
/// Pages kept rendered beyond the ones on screen, on each side.
const AHEAD: usize = 2;
/// A page counts as read after this long on it.
const DWELL: f64 = 4.0;

fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

// ----------------------------------------------------------------------------------- poppler

/// Every page's size in points, from `pdfinfo` (from papier's pdf.rs).
pub fn page_sizes(pdf: &Path) -> Option<Vec<(f32, f32)>> {
    let out = Command::new("pdfinfo").args(["-f", "1", "-l", "100000"]).arg(pdf).output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let sizes: Vec<(f32, f32)> = text
        .lines()
        .filter_map(|l| {
            // "Page    3 size: 444.96 x 594.96 pts"
            let rest = l.strip_prefix("Page")?.split_once("size:")?.1;
            let mut it = rest.split_whitespace();
            let w = it.next()?.parse().ok()?;
            it.next()?;
            let h = it.next()?.parse().ok()?;
            Some((w, h))
        })
        .collect();
    (!sizes.is_empty()).then_some(sizes)
}

/// The document's title, when it has one.
fn pdf_title(pdf: &Path) -> Option<String> {
    let out = Command::new("pdfinfo").arg(pdf).output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let title = text.lines().find_map(|l| l.strip_prefix("Title:"))?.trim();
    (!title.is_empty()).then(|| title.to_owned())
}

/// Render the part `crop` (points) of page `page0` (0-based) of a page `size` points big, at
/// `w`×`h` pixels, as RGB rows.
fn render_rgb(pdf: &Path, page0: usize, w: u32, h: u32, crop: [f32; 4], size: (f32, f32)) -> Option<(u32, u32, Vec<u8>)> {
    let n = (page0 + 1).to_string();
    // the whole page at the scale that makes the crop w wide, then just the crop out of it
    let k = w as f32 / (crop[2] - crop[0]).max(1.0);
    let (fw, fh) = ((size.0 * k).round() as u32, (size.1 * k).round() as u32);
    let (x, y) = ((crop[0] * k).round() as u32, (crop[1] * k).round() as u32);
    // low priority: rendering ahead must never steal frames from the notebook
    let out = Command::new("nice")
        .args(["-n", "15", "pdftoppm"])
        .args(["-f", &n, "-l", &n, "-aa", "yes", "-aaVector", "yes"])
        .args(["-scale-to-x", &fw.to_string(), "-scale-to-y", &fh.to_string()])
        .args(["-x", &x.to_string(), "-y", &y.to_string(), "-W", &w.to_string(), "-H", &h.to_string()])
        .arg(pdf)
        .output()
        .ok()?;
    parse_ppm(&out.stdout)
}

/// Binary PPM (P6, maxval 255) -> (width, height, RGB).
fn parse_ppm(data: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    let mut fields = Vec::new();
    let mut i = 0;
    while fields.len() < 4 && i < data.len() {
        while i < data.len() && data[i].is_ascii_whitespace() {
            i += 1;
        }
        if data.get(i) == Some(&b'#') {
            while i < data.len() && data[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        let start = i;
        while i < data.len() && !data[i].is_ascii_whitespace() {
            i += 1;
        }
        fields.push(std::str::from_utf8(&data[start..i]).ok()?.to_owned());
    }
    if fields.first().map(String::as_str) != Some("P6") || fields.get(3).map(String::as_str) != Some("255") {
        return None;
    }
    let (w, h): (u32, u32) = (fields[1].parse().ok()?, fields[2].parse().ok()?);
    let pixels = data.get(i + 1..i + 1 + (w * h * 3) as usize)?;
    Some((w, h, pixels.to_vec()))
}

// ----------------------------------------------------------------------------------- dark pages

/// How the pages look: as printed, by lamplight (charcoal paper, cream print), or as the notebook is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Look {
    Auto,
    Light,
    Dark,
}

impl Look {
    pub fn parse(s: &str) -> Option<Look> {
        match s {
            "auto" | "system" | "theme" => Some(Look::Auto),
            "light" | "day" | "paper" => Some(Look::Light),
            "dark" | "night" | "lamp" => Some(Look::Dark),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Look::Auto => "auto",
            Look::Light => "light",
            Look::Dark => "dark",
        }
    }

    /// The next one, for the button that goes through them.
    pub fn next(self) -> Look {
        match self {
            Look::Auto => Look::Dark,
            Look::Dark => Look::Light,
            Look::Light => Look::Auto,
        }
    }

    /// Dark pages, given whether the notebook is dark.
    pub fn dark(self, notebook_dark: bool) -> bool {
        match self {
            Look::Auto => notebook_dark,
            Look::Light => false,
            Look::Dark => true,
        }
    }
}

/// The dark notebook's paper and ink (theme.rs's DARK palette, as papier's lamplight).
pub const DARK_PAPER: u32 = 0x1e1c19;
const CREAM: u32 = 0xe6dfd2;

fn rgb3(c: u32) -> [f32; 3] {
    [(c >> 16 & 0xff) as f32, (c >> 8 & 0xff) as f32, (c & 0xff) as f32]
}

/// Where a page's pictures are (pixel boxes [x0, y0, x1, y1]), so dark mode can leave them alone (from
/// papier's ink.rs). Text is mostly paper with thin dark glyphs; photos are dense in mid-tones;
/// engravings and halftones are dense in ink. Cells are classified and smoothed, connected cells become
/// boxes, boxes that touch or nearly touch merge, and each box is tightened to where its content starts.
fn pictures(rgb: &[u8], w: u32, h: u32) -> Vec<[u32; 4]> {
    // cells keep about the same size on the page at any render width
    let cell = ((24.0 * w as f32 / 1404.0 * 1.6).round() as u32).max(8);
    let (cols, rows) = (w.div_ceil(cell) as usize, h.div_ceil(cell) as usize);
    let luma_at = |x: u32, y: u32| {
        let i = ((y * w + x) * 3) as usize;
        (rgb[i] as u32 * 299 + rgb[i + 1] as u32 * 587 + rgb[i + 2] as u32 * 114) / 1000
    };
    let mut raw = vec![false; cols * rows];
    for r in 0..rows {
        for c in 0..cols {
            let (mut mid, mut ink, mut paper, mut n) = (0u32, 0u32, 0u32, 0u32);
            for y in (r as u32 * cell..((r as u32 + 1) * cell).min(h)).step_by(2) {
                for x in (c as u32 * cell..((c as u32 + 1) * cell).min(w)).step_by(2) {
                    let i = ((y * w + x) * 3) as usize;
                    let (pr, pg, pb) = (rgb[i] as i32, rgb[i + 1] as i32, rgb[i + 2] as i32);
                    let l = (pr * 299 + pg * 587 + pb * 114) / 1000;
                    let chroma = pr.max(pg).max(pb) - pr.min(pg).min(pb);
                    if chroma > 40 || (50..=205).contains(&l) {
                        mid += 1;
                    } else if l < 50 {
                        ink += 1;
                    } else {
                        paper += 1;
                    }
                    n += 1;
                }
            }
            let n = n.max(1) as f32;
            raw[r * cols + c] = (mid as f32 / n > 0.30 && (paper as f32 / n) < 0.40) || ink as f32 / n > 0.45;
        }
    }
    let at = |m: &Vec<bool>, r: isize, c: isize| r >= 0 && c >= 0 && (r as usize) < rows && (c as usize) < cols && m[r as usize * cols + c as usize];
    let mut cells = vec![false; cols * rows];
    for r in 0..rows as isize {
        for c in 0..cols as isize {
            let votes = (-1..=1).flat_map(|dr| (-1..=1).map(move |dc| (dr, dc))).filter(|(dr, dc)| at(&raw, r + dr, c + dc)).count();
            cells[r as usize * cols + c as usize] = at(&raw, r, c) && votes >= 4 || votes >= 6;
        }
    }
    let mut seen = vec![false; cols * rows];
    let mut boxes: Vec<[usize; 4]> = Vec::new();
    for start in 0..cols * rows {
        if !cells[start] || seen[start] {
            continue;
        }
        let mut stack = vec![start];
        seen[start] = true;
        let mut bx = [usize::MAX, usize::MAX, 0, 0];
        while let Some(i) = stack.pop() {
            let (r, c) = (i / cols, i % cols);
            bx = [bx[0].min(c), bx[1].min(r), bx[2].max(c), bx[3].max(r)];
            for dr in -1isize..=1 {
                for dc in -1isize..=1 {
                    let (nr, nc) = (r as isize + dr, c as isize + dc);
                    if at(&cells, nr, nc) {
                        let j = nr as usize * cols + nc as usize;
                        if !seen[j] {
                            seen[j] = true;
                            stack.push(j);
                        }
                    }
                }
            }
        }
        boxes.push(bx);
    }
    let near = |a: &[usize; 4], b: &[usize; 4]| a[0] <= b[2] + 2 && b[0] <= a[2] + 2 && a[1] <= b[3] + 2 && b[1] <= a[3] + 2;
    loop {
        let mut merged = false;
        'outer: for i in 0..boxes.len() {
            for j in i + 1..boxes.len() {
                if near(&boxes[i], &boxes[j]) {
                    let b = boxes.remove(j);
                    let a = &mut boxes[i];
                    *a = [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])];
                    merged = true;
                    break 'outer;
                }
            }
        }
        if !merged {
            break;
        }
    }
    let mut out = Vec::new();
    for b in boxes {
        let (bw, bh) = (b[2] - b[0] + 1, b[3] - b[1] + 1);
        if bw < 3 || bh < 3 || bw * bh < 12 {
            continue; // a stray dense glyph cluster, not a figure
        }
        let x0 = (b[0].saturating_sub(1) as u32) * cell;
        let y0 = (b[1].saturating_sub(1) as u32) * cell;
        let x1 = ((b[2] as u32 + 2) * cell).min(w);
        let y1 = ((b[3] as u32 + 2) * cell).min(h);
        let mut t = [u32::MAX, u32::MAX, 0, 0];
        for y in (y0..y1).step_by(2) {
            for x in (x0..x1).step_by(2) {
                if luma_at(x, y) < 232 {
                    t = [t[0].min(x), t[1].min(y), (t[2]).max(x + 2), t[3].max(y + 2)];
                }
            }
        }
        if t[0] < t[2] && t[1] < t[3] {
            out.push([t[0], t[1], t[2].min(w), t[3].min(h)]);
        }
    }
    out
}

/// A page render by lamplight: lightness becomes charcoal -> cream (a reader's night mode), neutral so
/// print stays legible; pictures keep their look, only dimmed so they don't glare.
fn to_dark(rgb: &mut [u8], w: u32, h: u32) {
    let pics = pictures(rgb, w, h);
    let (paper, cream) = (rgb3(DARK_PAPER), rgb3(CREAM));
    for (i, px) in rgb.chunks_exact_mut(3).enumerate() {
        let (x, y) = (i as u32 % w, i as u32 / w);
        if pics.iter().any(|r| x >= r[0] && x < r[2] && y >= r[1] && y < r[3]) {
            for c in px.iter_mut() {
                *c = (*c as f32 * 0.82) as u8;
            }
            continue;
        }
        let l = 0.299 * px[0] as f32 + 0.587 * px[1] as f32 + 0.114 * px[2] as f32;
        let d = (1.0 - l / 255.0).clamp(0.0, 1.0);
        // ease the midtones so text stays crisp but not glaring
        let d = d.powf(0.9) * 0.92;
        for c in 0..3 {
            px[c] = (paper[c] + (cream[c] - paper[c]) * d) as u8;
        }
    }
}

/// A printed word on a page: its text and box (points from the page's top-left), and which line it is on.
#[derive(Clone, Debug, PartialEq)]
pub struct Word {
    pub text: String,
    pub r: [f32; 4],
    pub line: u32,
}

/// The words of page `page0`, in reading order.
fn extract_words(pdf: &Path, page0: usize) -> Vec<Word> {
    let n = (page0 + 1).to_string();
    let out = Command::new("pdftotext").args(["-bbox-layout", "-f", &n, "-l", &n]).arg(pdf).arg("-").output();
    out.map(|o| parse_bbox(&String::from_utf8_lossy(&o.stdout))).unwrap_or_default()
}

fn attr(tag: &str, name: &str) -> Option<f32> {
    let key = format!("{name}=\"");
    let at = tag.find(&key)? + key.len();
    tag[at..].split('"').next()?.parse().ok()
}

fn unescape(s: &str) -> String {
    if !s.contains('&') {
        return s.to_owned();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let Some(end) = rest.find(';').filter(|&e| e <= 10) else {
            out.push('&');
            rest = &rest[1..];
            continue;
        };
        let ent = &rest[1..end];
        let ch = match ent {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            e if e.starts_with("#x") => u32::from_str_radix(&e[2..], 16).ok().and_then(char::from_u32),
            e if e.starts_with('#') => e[1..].parse().ok().and_then(char::from_u32),
            _ => None,
        };
        match ch {
            Some(c) => {
                out.push(c);
                rest = &rest[end + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// `pdftotext -bbox-layout` XHTML -> words with their boxes and line numbers.
fn parse_bbox(xml: &str) -> Vec<Word> {
    let mut words = Vec::new();
    let mut line = 0u32;
    let mut rest = xml;
    while let Some(i) = rest.find('<') {
        rest = &rest[i..];
        if rest.starts_with("<line ") {
            line += 1;
        } else if rest.starts_with("<word ") {
            let Some(close) = rest.find('>') else { break };
            let tag = &rest[..close];
            let body = &rest[close + 1..];
            let Some(end) = body.find("</word>") else { break };
            let text = unescape(body[..end].trim());
            if let (Some(x0), Some(y0), Some(x1), Some(y1)) = (attr(tag, "xMin"), attr(tag, "yMin"), attr(tag, "xMax"), attr(tag, "yMax")) {
                if !text.is_empty() {
                    words.push(Word { text, r: [x0, y0, x1, y1], line });
                }
            }
            rest = &body[end..];
        }
        rest = &rest[1..];
    }
    words
}

// ----------------------------------------------------------------------------------- text matching

/// Letters and digits only, lowercased, ligatures opened: a form in which a quote matches the page
/// whatever the spacing, punctuation, quote marks or hyphenation at line ends.
fn fold(s: &str, out: &mut String) {
    for c in s.chars() {
        match c {
            'ﬀ' => out.push_str("ff"),
            'ﬁ' => out.push_str("fi"),
            'ﬂ' => out.push_str("fl"),
            'ﬃ' => out.push_str("ffi"),
            'ﬄ' => out.push_str("ffl"),
            c if c.is_alphanumeric() => out.extend(c.to_lowercase()),
            _ => {}
        }
    }
}

/// The run of words (first, last) where `quote` occurs (its `nth` occurrence, from 0).
fn find_quote(words: &[Word], quote: &str, nth: usize) -> Option<(usize, usize)> {
    let mut needle = String::new();
    fold(quote, &mut needle);
    if needle.is_empty() {
        return None;
    }
    let mut hay = String::new();
    // byte offset in `hay` where each word starts
    let mut starts = Vec::with_capacity(words.len());
    for w in words {
        starts.push(hay.len());
        fold(&w.text, &mut hay);
    }
    let word_at = |b: usize| starts.partition_point(|&s| s <= b).saturating_sub(1);
    let mut from = 0;
    let mut seen = 0;
    while let Some(i) = hay[from..].find(&needle) {
        let at = from + i;
        if seen == nth {
            return Some((word_at(at), word_at(at + needle.len() - 1)));
        }
        seen += 1;
        from = at + hay[at..].chars().next().map_or(1, char::len_utf8);
    }
    None
}

/// The text of a run of words: spaced, with a word hyphenated across a line end put back together.
fn words_text(words: &[Word]) -> String {
    let mut out = String::new();
    for (i, w) in words.iter().enumerate() {
        if i > 0 {
            let prev = &words[i - 1];
            let joined = prev.line != w.line && prev.text.ends_with('-') && prev.text.len() > 1;
            if joined {
                out.pop();
            } else {
                out.push(' ');
            }
        }
        out.push_str(&w.text);
    }
    out
}

/// One band per line over a run of words (points).
fn line_rects(words: &[Word]) -> Vec<[f32; 4]> {
    let mut rects: Vec<(u32, [f32; 4])> = Vec::new();
    for w in words {
        match rects.last_mut() {
            Some((line, r)) if *line == w.line && (w.r[0] - r[2]).abs() < 40.0 => {
                r[0] = r[0].min(w.r[0]);
                r[1] = r[1].min(w.r[1]);
                r[2] = r[2].max(w.r[2]);
                r[3] = r[3].max(w.r[3]);
            }
            _ => rects.push((w.line, w.r)),
        }
    }
    rects.into_iter().map(|(_, r)| [r[0] - 0.8, r[1] - 0.6, r[2] + 0.8, r[3] + 0.6]).collect()
}

/// The words a highlighter stroke went over (points on the page): the run from the first to the
/// last word it touched, as selecting text would.
fn snap(words: &[Word], pts: &[(f32, f32)]) -> Option<(usize, usize)> {
    let mut hit: Option<(usize, usize)> = None;
    for (i, w) in words.iter().enumerate() {
        let h = w.r[3] - w.r[1];
        let (y0, y1) = (w.r[1] + h * 0.1, w.r[3] - h * 0.1);
        let touched = pts.iter().any(|&(x, y)| x >= w.r[0] - 1.0 && x <= w.r[2] + 1.0 && y >= y0 && y <= y1);
        // a quick flick can skip over a short word between samples
        let crossed = pts.windows(2).any(|p| {
            let ((ax, ay), (bx, by)) = (p[0], p[1]);
            let my = (ay + by) / 2.0;
            my >= y0 && my <= y1 && ax.min(bx) <= w.r[2] && ax.max(bx) >= w.r[0]
        });
        if touched || crossed {
            hit = Some(hit.map_or((i, i), |(a, b)| (a.min(i), b.max(i))));
        }
    }
    hit
}

/// A printed page number on a page: a number alone in its top or bottom margin.
fn printed_label(words: &[Word], page_h: f32) -> Option<String> {
    let roman = |s: &str| !s.is_empty() && s.chars().all(|c| "ivxlc".contains(c));
    words
        .iter()
        .filter(|w| w.r[3] < page_h * 0.09 || w.r[1] > page_h * 0.91)
        .find(|w| w.text.chars().all(|c| c.is_ascii_digit()) && w.text.len() <= 4 || roman(&w.text))
        .map(|w| w.text.clone())
}

// ----------------------------------------------------------------------------------- saved state

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Highlight {
    pub id: u64,
    /// 0-based.
    pub page: usize,
    /// The words highlighted (empty where the page has no text under it, as on a figure).
    pub text: String,
    /// Bands over it, in points.
    pub rects: Vec<[f32; 4]>,
    /// When (unix seconds).
    pub at: f64,
    /// Made by the agent (book_highlight), not the pen.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub by_agent: bool,
    /// A note written on it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// A change to the highlights, for undo and redo.
enum Change {
    Added(Vec<Highlight>),
    Removed(Vec<Highlight>),
    Noted { id: u64, before: Option<String>, after: Option<String> },
}

impl Change {
    fn what(&self) -> String {
        let (verb, hs) = match self {
            Change::Added(hs) => ("highlighting", hs),
            Change::Removed(hs) => ("removing", hs),
            Change::Noted { after: None, .. } => return "removing a note".to_owned(),
            Change::Noted { before: None, .. } => return "adding a note".to_owned(),
            Change::Noted { .. } => return "editing a note".to_owned(),
        };
        match hs.as_slice() {
            [h] if !h.text.is_empty() => format!("{verb} \"{}\"", clip(&h.text, 40)),
            [_] => format!("{verb} a highlight"),
            hs => format!("{verb} {} highlights", hs.len()),
        }
    }
}

fn clip(s: &str, n: usize) -> String {
    if s.chars().count() <= n { s.to_owned() } else { format!("{}…", s.chars().take(n).collect::<String>()) }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Visit {
    page: usize,
    from: f64,
    to: f64,
}

/// What a book keeps between runs, beside the PDF's path (one file per book, whichever notebook is open).
#[derive(Serialize, Deserialize)]
struct State {
    #[serde(default)]
    scroll: f32,
    #[serde(default)]
    highlights: Vec<Highlight>,
    #[serde(default)]
    visits: Vec<Visit>,
    #[serde(default)]
    next_id: u64,
    /// When the agent last heard about the book with a message, and the time before that.
    #[serde(default)]
    told_at: f64,
    #[serde(default)]
    prev_told_at: f64,
    /// Show only where the print is (margins trimmed), and how far zoomed in.
    #[serde(default = "yes")]
    trim: bool,
    #[serde(default = "one")]
    zoom: f32,
}

fn yes() -> bool {
    true
}

fn one() -> f32 {
    1.0
}

impl Default for State {
    fn default() -> Self {
        serde_json::from_str("{}").unwrap()
    }
}

/// Where the print is on the book's pages, for left and right pages (index parity) apart, as fractions
/// of the page [x0, y0, x1, y1]: the words' boxes over a run of pages from its middle, a little padded.
/// None when too little text was found to tell.
fn find_crops(pdf: &Path, sizes: &[(f32, f32)]) -> Option<[[f32; 4]; 2]> {
    let n = sizes.len();
    let (from, to) = if n > 60 { (n / 5, n / 5 + 40) } else { (0, n - 1) };
    let out = Command::new("pdftotext").args(["-bbox", "-f", &(from + 1).to_string(), "-l", &(to + 1).to_string()]).arg(pdf).arg("-").output().ok()?;
    let xml = String::from_utf8_lossy(&out.stdout);
    let mut boxes: [Vec<[f32; 4]>; 2] = [Vec::new(), Vec::new()];
    for (i, page) in xml.split("<page ").skip(1).enumerate() {
        let p = from + i;
        let Some(&(w, h)) = sizes.get(p) else { break };
        for word in parse_bbox(page) {
            let r = [word.r[0] / w, word.r[1] / h, word.r[2] / w, word.r[3] / h];
            // marks right at the page's edge (crop marks, bleed) are not the print
            if r[0] > 0.015 && r[1] > 0.015 && r[2] < 0.985 && r[3] < 0.985 {
                boxes[p % 2].push(r);
            }
        }
    }
    let crop = |b: &mut Vec<[f32; 4]>| -> Option<[f32; 4]> {
        if b.len() < 40 {
            return None;
        }
        // the outermost print of all: a hanging section number must not be cut off
        let pick = |b: &mut Vec<[f32; 4]>, k: usize, hi: bool| {
            let v = b.iter().map(|r| r[k]);
            if hi { v.fold(0.0f32, f32::max) } else { v.fold(1.0f32, f32::min) }
        };
        let (pad_x, pad_y) = (0.035, 0.025);
        let r = [
            (pick(b, 0, false) - pad_x).max(0.0),
            (pick(b, 1, false) - pad_y).max(0.0),
            (pick(b, 2, true) + pad_x).min(1.0),
            (pick(b, 3, true) + pad_y).min(1.0),
        ];
        (r[2] - r[0] > 0.3 && r[3] - r[1] > 0.3).then_some(r)
    };
    let even = crop(&mut boxes[0]);
    let odd = crop(&mut boxes[1]);
    match (even, odd) {
        (Some(e), Some(o)) => Some([e, o]),
        (Some(c), None) | (None, Some(c)) => Some([c, c]),
        _ => None,
    }
}

fn state_path(pdf: &Path) -> PathBuf {
    // FNV-1a: stable from run to run.
    let mut h: u64 = 0xcbf29ce484222325;
    for b in pdf.to_string_lossy().bytes() {
        h = (h ^ b as u64).wrapping_mul(0x100000001b3);
    }
    crate::notebook::data_dir().join("books").join(format!("{h:016x}.json"))
}

// ----------------------------------------------------------------------------------- background work

enum Job {
    /// The part `crop` (points) of a page, `w`×`h` pixels.
    Render { page: usize, w: u32, h: u32, dark: bool, crop: [f32; 4], size: (f32, f32) },
    Text { page: usize },
}

enum Done {
    Image { page: usize, w: u32, h: u32, dark: bool, bgra: Vec<u8> },
    Text { page: usize, words: Vec<Word> },
    Failed { page: usize },
}

/// Jobs waiting (the newest is done first: it is what the human is looking at now) and whether the reader is gone.
type Queue = Arc<(Mutex<(VecDeque<Job>, bool)>, Condvar)>;

fn spawn_worker(pdf: PathBuf, queue: Queue, done: Sender<Done>) {
    std::thread::spawn(move || {
        loop {
            let job = {
                let (lock, cv) = &*queue;
                let mut q = lock.lock().unwrap();
                loop {
                    if q.1 {
                        return;
                    }
                    if let Some(j) = q.0.pop_back() {
                        break j;
                    }
                    q = cv.wait(q).unwrap();
                }
            };
            let out = match job {
                Job::Render { page, w, h, dark, crop, size } => match render_rgb(&pdf, page, w, h, crop, size) {
                    Some((w, h, mut rgb)) => {
                        if dark {
                            to_dark(&mut rgb, w, h);
                        }
                        let mut bgra = Vec::with_capacity((w * h * 4) as usize);
                        for p in rgb.chunks_exact(3) {
                            bgra.extend_from_slice(&[p[2], p[1], p[0], 255]);
                        }
                        Done::Image { page, w, h, dark, bgra }
                    }
                    None => Done::Failed { page },
                },
                Job::Text { page } => Done::Text { page, words: extract_words(&pdf, page) },
            };
            if done.send(out).is_err() {
                return;
            }
        }
    });
}

// ----------------------------------------------------------------------------------- the reader

/// Where the book's body is in the window, and the screen's pixel density.
#[derive(Clone, Copy)]
pub struct View {
    pub body: Rect,
    pub sf: f32,
    /// The reader's zoom (1: a page fills the width).
    pub zoom: f32,
}

impl View {
    /// Window px per unit.
    pub fn s(&self) -> f32 {
        (self.body.w - 2.0 * MARGIN).max(40.0) / UNIT_W * self.zoom
    }

    /// The body's height in units.
    fn h_units(&self) -> f32 {
        (self.body.h - MARGIN) / self.s()
    }
}

/// A run of words the agent is pointing at, for a while.
pub struct Mark {
    page: usize,
    rects: Vec<[f32; 4]>,
    pub note: Option<String>,
    born: Instant,
    until: Instant,
}

/// The highlighter stroke being drawn (points on its page), or the eraser going over highlights.
struct Live {
    page: usize,
    pts: Vec<(f32, f32)>,
    erase: bool,
    erased: Vec<Highlight>,
}

/// What the pen did on the book.
pub enum PenUp {
    Nothing,
    Tap,
    Highlighted(String),
    Erased(usize),
}

/// Undo or redo on the book's highlights: what it did, or None when there is nothing to do.
pub enum Step {
    Undid(String),
    Redid(String),
}

/// What to paint for the book, owned (it goes into a canvas).
pub struct Scene {
    pages: Vec<(Rect, Option<Arc<RenderImage>>)>,
    highlights: Vec<Rect>,
    marks: Vec<(Rect, f32)>,
    live: Option<(Vec<(f32, f32)>, f32, bool)>,
    sf: f32,
    dark: bool,
}

/// A note beside a mark: where (window px) and what.
pub struct NoteAt {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub text: String,
    pub alpha: f32,
}

pub struct Reader {
    pub path: PathBuf,
    pub title: String,
    sizes: Vec<(f32, f32)>,
    /// Top of each page in units.
    tops: Vec<f32>,
    total: f32,
    state: State,
    pub scroll: f32,
    target: Option<f32>,
    momentum: f32,
    /// Each page's render: its width and whether it is dark.
    images: HashMap<usize, (u32, bool, Arc<RenderImage>)>,
    /// The pages are shown dark (set by the panel from the look and the notebook's theme).
    pub dark: bool,
    /// Where the print is (see find_crops), once found; how far scrolled sideways when zoomed (units).
    crops: Option<[[f32; 4]; 2]>,
    crops_rx: Option<Receiver<Option<[[f32; 4]; 2]>>>,
    scroll_x: f32,
    /// GPU images no longer needed: the window lets go of them on its next frame.
    pub retired: Vec<Arc<RenderImage>>,
    asked: HashSet<usize>,
    text: HashMap<usize, Arc<Vec<Word>>>,
    asked_text: HashSet<usize>,
    queue: Queue,
    done: Receiver<Done>,
    live: Option<Live>,
    pub marks: Vec<Mark>,
    /// Changes to the highlights this session, to undo and to redo.
    undo: Vec<Change>,
    redo: Vec<Change>,
    /// The page being read, and since when (it becomes a visit after DWELL).
    current: usize,
    current_since: f64,
    changed: Option<Instant>,
    last_tick: Instant,
}

impl Drop for Reader {
    fn drop(&mut self) {
        self.save();
        let (lock, cv) = &*self.queue;
        lock.lock().unwrap().1 = true;
        cv.notify_all();
    }
}

impl Reader {
    /// Put the book away: its state is saved (on drop), and every page texture it holds is handed back.
    pub fn close(mut self) -> Vec<Arc<RenderImage>> {
        let mut out = std::mem::take(&mut self.retired);
        out.extend(self.images.drain().map(|(_, (_, _, img))| img));
        out
    }

    pub fn open(path: &Path) -> Result<Self, String> {
        let path = path.canonicalize().map_err(|e| format!("{}: {e}", path.display()))?;
        if !path.extension().is_some_and(|e| e.eq_ignore_ascii_case("pdf")) {
            return Err(format!("{} is not a PDF", path.display()));
        }
        let sizes = page_sizes(&path).ok_or_else(|| format!("cannot read {} (is poppler installed?)", path.display()))?;
        let title = pdf_title(&path).unwrap_or_else(|| path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default());
        let state: State = std::fs::read_to_string(state_path(&path)).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
        let queue: Queue = Arc::new((Mutex::new((VecDeque::new(), false)), Condvar::new()));
        let (tx, done) = channel();
        spawn_worker(path.clone(), queue.clone(), tx);
        let (ctx, crx) = channel();
        let (p, sz) = (path.clone(), sizes.clone());
        std::thread::spawn(move || {
            let _ = ctx.send(find_crops(&p, &sz));
        });
        let scroll = state.scroll;
        let mut reader = Self {
            path,
            title,
            sizes,
            tops: Vec::new(),
            total: 0.0,
            state,
            scroll,
            target: None,
            momentum: 0.0,
            images: HashMap::new(),
            dark: false,
            crops: None,
            crops_rx: Some(crx),
            scroll_x: 0.0,
            retired: Vec::new(),
            asked: HashSet::new(),
            text: HashMap::new(),
            asked_text: HashSet::new(),
            queue,
            done,
            live: None,
            marks: Vec::new(),
            undo: Vec::new(),
            redo: Vec::new(),
            current: usize::MAX,
            current_since: now(),
            changed: None,
            last_tick: Instant::now(),
        };
        reader.layout();
        Ok(reader)
    }

    /// The part of a page shown, in points: where its print is when trimmed, or all of it.
    fn crop(&self, page: usize) -> [f32; 4] {
        let (w, h) = self.sizes[page];
        match self.crops.filter(|_| self.state.trim) {
            Some(c) => {
                let c = c[page % 2];
                [c[0] * w, c[1] * h, c[2] * w, c[3] * h]
            }
            None => [0.0, 0.0, w, h],
        }
    }

    /// Stack the pages again (the crop changed), keeping the same place in view.
    fn layout(&mut self) {
        let at = (!self.tops.is_empty()).then(|| {
            let p = self.page_at(self.scroll);
            (p, (self.scroll - self.tops[p]) / self.page_h(p))
        });
        self.tops.clear();
        let mut y = 0.0;
        for p in 0..self.pages() {
            self.tops.push(y);
            y += self.page_h(p) + GAP;
        }
        self.total = y;
        if let Some((p, f)) = at {
            self.scroll = self.tops[p] + f * self.page_h(p);
            self.target = None;
        }
    }

    pub fn trim(&self) -> bool {
        self.state.trim
    }

    pub fn set_trim(&mut self, on: bool) {
        self.state.trim = on;
        self.layout();
        // renders of the other crop are the wrong picture, not just the wrong size
        self.asked.clear();
        self.retired.extend(self.images.drain().map(|(_, (_, _, i))| i));
        self.changed.get_or_insert_with(Instant::now);
    }

    pub fn zoom(&self) -> f32 {
        self.state.zoom
    }

    /// Zoom in or out (1: a page fills the panel's width), keeping the line a third of the way down where it is.
    pub fn set_zoom(&mut self, zoom: f32) {
        self.state.zoom = (zoom * 20.0).round().clamp(10.0, 60.0) / 20.0;
        if self.state.zoom <= 1.0 {
            self.scroll_x = 0.0;
        }
        self.changed.get_or_insert_with(Instant::now);
    }

    /// Show the pages dark (or not); pages already rendered the other way are rendered again.
    pub fn set_dark(&mut self, dark: bool) {
        if self.dark != dark {
            self.dark = dark;
            self.asked.clear();
        }
    }

    /// Scroll sideways (window px), when zoomed past the panel's width.
    pub fn pan_by(&mut self, view: View, dx_px: f32) {
        let s = view.s();
        let room = (UNIT_W - (view.body.w - 2.0 * MARGIN) / s).max(0.0);
        self.scroll_x = (self.scroll_x + dx_px / s).clamp(0.0, room);
    }

    pub fn pages(&self) -> usize {
        self.sizes.len()
    }

    fn page_h(&self, page: usize) -> f32 {
        let c = self.crop(page);
        UNIT_W * (c[3] - c[1]) / (c[2] - c[0]).max(1.0)
    }

    /// A height on a page (points) as a height in the column (units).
    fn unit_y(&self, page: usize, y: f32) -> f32 {
        let c = self.crop(page);
        self.tops[page] + (y - c[1]) * UNIT_W / (c[2] - c[0]).max(1.0)
    }

    /// The page at a height in the column (units).
    fn page_at(&self, y: f32) -> usize {
        self.tops.partition_point(|&t| t <= y).saturating_sub(1).min(self.pages() - 1)
    }

    /// The pages on screen, first to last.
    fn visible(&self, view: View) -> (usize, usize) {
        let a = self.page_at(self.scroll);
        let b = self.page_at(self.scroll + view.h_units());
        (a, b)
    }

    /// The page being read: the one under a line a third of the way down.
    pub fn page(&self, view: View) -> usize {
        self.page_at(self.scroll + view.h_units() * 0.33)
    }

    /// A page's rect in the window.
    fn page_rect(&self, view: View, page: usize) -> Rect {
        let s = view.s();
        let w = UNIT_W * s;
        // narrower than the panel (zoomed out): centred; wider: scrolled sideways
        let x = if w < view.body.w - 2.0 * MARGIN { view.body.x + (view.body.w - w) / 2.0 } else { view.body.x + MARGIN - self.scroll_x * s };
        Rect::new(x, view.body.y + MARGIN + (self.tops[page] - self.scroll) * s, w, self.page_h(page) * s)
    }

    /// A rect in points on a page, in the window.
    fn to_window(&self, view: View, page: usize, r: [f32; 4]) -> Rect {
        let p = self.page_rect(view, page);
        let c = self.crop(page);
        let k = p.w / (c[2] - c[0]).max(1.0);
        Rect::new(p.x + (r[0] - c[0]) * k, p.y + (r[1] - c[1]) * k, (r[2] - r[0]) * k, (r[3] - r[1]) * k)
    }

    /// A window point on a page: which page, and where on it in points.
    fn to_page(&self, view: View, x: f32, y: f32, page: Option<usize>) -> Option<(usize, f32, f32)> {
        let s = view.s();
        let uy = (y - view.body.y - MARGIN) / s + self.scroll;
        let page = page.unwrap_or_else(|| self.page_at(uy));
        let p = self.page_rect(view, page);
        let c = self.crop(page);
        let k = (c[2] - c[0]) / p.w;
        let (px_, py) = (c[0] + (x - p.x) * k, c[1] + (y - p.y) * k);
        let inside = px_ >= c[0] && py >= c[1] && px_ <= c[2] && py <= c[3];
        (inside || self.live.is_some()).then_some((page, px_.clamp(c[0], c[2]), py.clamp(c[1], c[3])))
    }

    fn max_scroll(&self, view: View) -> f32 {
        (self.total - view.h_units() * 0.5).max(0.0)
    }

    pub fn scroll_by(&mut self, view: View, dy_px: f32) {
        self.target = None;
        self.scroll = (self.scroll + dy_px / view.s()).clamp(0.0, self.max_scroll(view));
        self.changed.get_or_insert_with(Instant::now);
    }

    /// Let go of a finger drag at this speed (window px/s, down the column).
    pub fn fling(&mut self, view: View, speed: f32) {
        self.momentum = speed / view.s();
    }

    pub fn stop(&mut self) {
        self.momentum = 0.0;
    }

    /// Turn to a page (0-based): its top a little below the top of the panel.
    pub fn goto(&mut self, page: usize) {
        let page = page.min(self.pages() - 1);
        self.momentum = 0.0;
        self.target = Some((self.tops[page] - 6.0).max(0.0));
    }

    /// Bring a band on a page into view (about a third of the way down) if it is not.
    fn reveal(&mut self, view: View, page: usize, r: [f32; 4]) {
        let (top, bottom) = (self.unit_y(page, r[1]), self.unit_y(page, r[3]));
        let h = view.h_units();
        if top < self.scroll + 10.0 || bottom > self.scroll + h - 20.0 {
            self.momentum = 0.0;
            self.target = Some((top - h * 0.3).clamp(0.0, self.max_scroll(view)));
        }
    }

    /// The words of a page, from the cache or read now.
    fn words(&mut self, page: usize) -> Arc<Vec<Word>> {
        if let Some(w) = self.text.get(&page) {
            return w.clone();
        }
        let w = Arc::new(extract_words(&self.path, page));
        self.text.insert(page, w.clone());
        w
    }

    fn label(&mut self, page: usize) -> Option<String> {
        let h = self.sizes[page].1;
        printed_label(&self.words(page), h)
    }

    /// "page 30 (printed 5)".
    fn page_name(&mut self, page: usize) -> String {
        match self.label(page).filter(|l| *l != (page + 1).to_string()) {
            Some(l) => format!("page {} (printed {l})", page + 1),
            None => format!("page {}", page + 1),
        }
    }

    fn ask(&self, job: Job) {
        let (lock, cv) = &*self.queue;
        let mut q = lock.lock().unwrap();
        if let Job::Render { page, .. } = job {
            q.0.retain(|j| !matches!(j, Job::Render { page: p, .. } if *p == page));
        }
        q.0.push_back(job);
        cv.notify_one();
    }

    /// Once a frame: take finished renders, ask for the pages coming into view, glide, keep the
    /// reading log, let marks fade, and save after a pause. `view`: where the book is on screen, if it is;
    /// `reading`: the human can see it (the window is in front).
    pub fn tick(&mut self, view: Option<View>, reading: bool) -> bool {
        let dt = self.last_tick.elapsed().as_secs_f32().min(0.05);
        self.last_tick = Instant::now();
        let mut dirty = false;
        if let Some(found) = self.crops_rx.as_ref().and_then(|rx| rx.try_recv().ok()) {
            self.crops_rx = None;
            self.crops = found;
            if self.crops.is_some() && self.state.trim {
                self.layout();
                self.asked.clear();
                self.retired.extend(self.images.drain().map(|(_, (_, _, i))| i));
                dirty = true;
            }
        }
        for d in self.done.try_iter().collect::<Vec<_>>() {
            match d {
                Done::Image { page, w, h, dark, bgra } => {
                    self.asked.remove(&page);
                    if let Some(buf) = image::RgbaImage::from_raw(w, h, bgra) {
                        let img = Arc::new(RenderImage::new(vec![image::Frame::new(buf)]));
                        if let Some((_, _, old)) = self.images.insert(page, (w, dark, img)) {
                            self.retired.push(old);
                        }
                        dirty = true;
                    }
                }
                Done::Text { page, words } => {
                    self.text.entry(page).or_insert_with(|| Arc::new(words));
                }
                Done::Failed { page } => {
                    self.asked.remove(&page);
                }
            }
        }
        if let Some(t) = self.target {
            let k = (dt * 12.0).min(1.0);
            self.scroll += (t - self.scroll) * k;
            if (t - self.scroll).abs() < 0.5 {
                self.scroll = t;
                self.target = None;
            }
            self.changed.get_or_insert_with(Instant::now);
            dirty = true;
        } else if let Some(view) = view.filter(|_| self.momentum.abs() > 1.0) {
            self.scroll = (self.scroll + self.momentum * dt).clamp(0.0, self.max_scroll(view));
            self.momentum *= (-3.2 * dt).exp();
            self.changed.get_or_insert_with(Instant::now);
            dirty = true;
        }
        let n = self.marks.len();
        self.marks.retain(|m| Instant::now() < m.until);
        dirty |= !self.marks.is_empty() || n != self.marks.len();
        if self.changed.is_some_and(|c| c.elapsed() > Duration::from_secs(2)) {
            self.save();
        }
        let Some(view) = view else {
            self.current = usize::MAX;
            return dirty;
        };
        // Pages on screen, sharp at the panel's width; a couple either side ready to scroll to.
        let (a, b) = self.visible(view);
        let keep = (a.saturating_sub(AHEAD), (b + AHEAD).min(self.pages() - 1));
        for page in (keep.0..=keep.1).rev().chain(a..=b) {
            let p = self.page_rect(view, page);
            let (w, h) = ((p.w * view.sf).round().max(1.0) as u32, (p.h * view.sf).round().max(1.0) as u32);
            let have = self.images.get(&page).map(|(iw, d, _)| (*iw, *d));
            let stale = have.is_none_or(|(iw, d)| d != self.dark || (iw as f32 - w as f32).abs() > w as f32 * 0.08);
            if stale && !self.asked.contains(&page) && w < 8192 {
                self.asked.insert(page);
                self.ask(Job::Render { page, w, h, dark: self.dark, crop: self.crop(page), size: self.sizes[page] });
            }
            if !self.text.contains_key(&page) && self.asked_text.insert(page) {
                self.ask(Job::Text { page });
            }
        }
        let far: Vec<usize> = self.images.keys().copied().filter(|&p| p + AHEAD + 2 < keep.0 || p > keep.1 + AHEAD + 2).collect();
        for p in far {
            if let Some((_, _, img)) = self.images.remove(&p) {
                self.retired.push(img);
            }
        }
        if self.text.len() > 64 {
            let (lo, hi) = (keep.0.saturating_sub(8), keep.1 + 8);
            self.text.retain(|&p, _| p >= lo && p <= hi);
            self.asked_text.retain(|&p| p >= lo && p <= hi);
        }
        // The reading log: a page becomes a visit once read for a while; it grows while they stay.
        let t = now();
        let page = self.page(view);
        if !reading || page != self.current {
            self.current = if reading { page } else { usize::MAX };
            self.current_since = t;
        } else if t - self.current_since >= DWELL {
            match self.state.visits.last_mut() {
                Some(v) if v.page == page && t - v.to < 30.0 => v.to = t,
                _ => self.state.visits.push(Visit { page, from: self.current_since, to: t }),
            }
            if self.state.visits.len() > 4000 {
                self.state.visits.drain(..1000);
            }
        }
        dirty
    }

    pub fn save(&mut self) {
        self.changed = None;
        self.state.scroll = self.scroll;
        let path = state_path(&self.path);
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let mut v = serde_json::to_value(&self.state).unwrap_or(Value::Null);
        v["path"] = json!(self.path);
        let _ = std::fs::write(path, v.to_string());
    }

    // ------------------------------------------------------------------------------- the pen

    pub fn inking(&self) -> bool {
        self.live.is_some()
    }

    /// Drop the stroke being drawn (the book went off screen under it).
    pub fn cancel(&mut self) {
        self.live = None;
    }

    /// The pen (or a mouse drag) on the book: down/move with `touching`, then up. Highlights, or with
    /// `erase` rubs out the highlights it goes over.
    pub fn pen(&mut self, view: View, x: f32, y: f32, touching: bool, erase: bool) -> Option<PenUp> {
        if touching {
            let page = self.live.as_ref().map(|l| l.page);
            let Some((page, px_, py)) = self.to_page(view, x, y, page) else { return None };
            let live = self.live.get_or_insert(Live { page, pts: Vec::new(), erase, erased: Vec::new() });
            live.pts.push((px_, py));
            if live.erase {
                let (gone, kept): (Vec<Highlight>, Vec<Highlight>) =
                    std::mem::take(&mut self.state.highlights).into_iter().partition(|h| h.page == page && hit(h, px_, py, 3.0));
                self.state.highlights = kept;
                if !gone.is_empty() {
                    self.changed.get_or_insert_with(Instant::now);
                    if let Some(l) = self.live.as_mut() {
                        l.erased.extend(gone);
                    }
                }
            }
            return None;
        }
        let live = self.live.take()?;
        if live.erase {
            let n = live.erased.len();
            if n == 0 {
                return Some(PenUp::Nothing);
            }
            self.record(Change::Removed(live.erased));
            return Some(PenUp::Erased(n));
        }
        let (x0, x1) = live.pts.iter().fold((f32::MAX, f32::MIN), |(a, b), p| (a.min(p.0), b.max(p.0)));
        let (y0, y1) = live.pts.iter().fold((f32::MAX, f32::MIN), |(a, b), p| (a.min(p.1), b.max(p.1)));
        if x1 - x0 < 4.0 && y1 - y0 < 4.0 {
            return Some(PenUp::Tap);
        }
        let words = self.words(live.page);
        let (text, rects) = match snap(&words, &live.pts) {
            Some((a, b)) => (words_text(&words[a..=b]), line_rects(&words[a..=b])),
            // Nothing printed under it (a figure, a scanned page): keep the area it covered.
            None => (String::new(), vec![[x0 - 2.0, y0 - 5.0, x1 + 2.0, y1 + 5.0]]),
        };
        self.add_highlight(live.page, text.clone(), rects, false);
        Some(PenUp::Highlighted(text))
    }

    // ------------------------------------------------------------------------------- highlights

    fn add_highlight(&mut self, page: usize, text: String, rects: Vec<[f32; 4]>, by_agent: bool) -> u64 {
        self.state.next_id += 1;
        let h = Highlight { id: self.state.next_id, page, text, rects, at: now(), by_agent, note: None };
        self.state.highlights.push(h.clone());
        self.record(Change::Added(vec![h]));
        self.state.next_id
    }

    /// Take highlights away by id; what was taken (and can be undone).
    pub fn remove_highlights(&mut self, ids: &[u64]) -> Vec<Highlight> {
        let (gone, kept): (Vec<Highlight>, Vec<Highlight>) = std::mem::take(&mut self.state.highlights).into_iter().partition(|h| ids.contains(&h.id));
        self.state.highlights = kept;
        if !gone.is_empty() {
            self.record(Change::Removed(gone.clone()));
        }
        gone
    }

    pub fn highlight(&self, id: u64) -> Option<&Highlight> {
        self.state.highlights.iter().find(|h| h.id == id)
    }

    /// Write a highlight's note (None or blank: no note). False: no such highlight, or no change.
    pub fn set_note(&mut self, id: u64, note: Option<String>) -> bool {
        let after = note.map(|n| n.trim().to_owned()).filter(|n| !n.is_empty());
        let Some(h) = self.state.highlights.iter_mut().find(|h| h.id == id) else { return false };
        if h.note == after {
            return false;
        }
        let before = std::mem::replace(&mut h.note, after.clone());
        self.record(Change::Noted { id, before, after });
        true
    }

    /// Where a highlight is in the window: the box around its bands.
    pub fn highlight_rect(&self, view: View, id: u64) -> Option<Rect> {
        let h = self.highlight(id)?;
        let rs: Vec<Rect> = h.rects.iter().map(|&r| self.to_window(view, h.page, r)).collect();
        let x0 = rs.iter().map(|r| r.x).fold(f32::MAX, f32::min);
        let y0 = rs.iter().map(|r| r.y).fold(f32::MAX, f32::min);
        let x1 = rs.iter().map(|r| r.x + r.w).fold(f32::MIN, f32::max);
        let y1 = rs.iter().map(|r| r.y + r.h).fold(f32::MIN, f32::max);
        (x1 > x0).then(|| Rect::new(x0, y0, x1 - x0, y1 - y0))
    }

    /// The notes on highlights on screen, under each (`skip`: the one being edited).
    pub fn highlight_notes(&self, view: View, skip: Option<u64>) -> Vec<NoteAt> {
        let (a, b) = self.visible(view);
        self.state
            .highlights
            .iter()
            .filter(|h| h.page >= a && h.page <= b && Some(h.id) != skip)
            .filter_map(|h| {
                let text = h.note.clone()?;
                let last = self.to_window(view, h.page, *h.rects.last()?);
                let page = self.page_rect(view, h.page);
                Some(NoteAt { x: page.x + 12.0, y: last.y + last.h + 4.0, w: page.w - 24.0, text, alpha: 1.0 })
            })
            .collect()
    }

    /// The highlight under a point in the window, topmost (latest) first.
    pub fn highlight_at(&self, view: View, x: f32, y: f32) -> Option<u64> {
        let (page, px_, py) = self.to_page(view, x, y, None)?;
        self.state.highlights.iter().rev().find(|h| h.page == page && hit(h, px_, py, 1.0)).map(|h| h.id)
    }

    fn record(&mut self, change: Change) {
        self.undo.push(change);
        if self.undo.len() > 200 {
            self.undo.remove(0);
        }
        self.redo.clear();
        self.changed.get_or_insert_with(Instant::now);
    }

    /// Put a change in or take it out again (`forward`: as it was made).
    fn apply(&mut self, change: &Change, forward: bool) {
        let (hs, add) = match change {
            Change::Added(hs) => (hs, forward),
            Change::Removed(hs) => (hs, !forward),
            Change::Noted { id, before, after } => {
                if let Some(h) = self.state.highlights.iter_mut().find(|h| h.id == *id) {
                    h.note = if forward { after.clone() } else { before.clone() };
                }
                self.changed.get_or_insert_with(Instant::now);
                return;
            }
        };
        let ids: Vec<u64> = hs.iter().map(|h| h.id).collect();
        self.state.highlights.retain(|h| !ids.contains(&h.id));
        if add {
            self.state.highlights.extend(hs.iter().cloned());
            self.state.highlights.sort_by(|a, b| a.at.total_cmp(&b.at));
        }
        self.changed.get_or_insert_with(Instant::now);
    }

    pub fn undo(&mut self) -> Option<Step> {
        let c = self.undo.pop()?;
        self.apply(&c, false);
        let what = c.what();
        self.redo.push(c);
        Some(Step::Undid(what))
    }

    pub fn redo(&mut self) -> Option<Step> {
        let c = self.redo.pop()?;
        self.apply(&c, true);
        let what = c.what();
        self.undo.push(c);
        Some(Step::Redid(what))
    }

    // ------------------------------------------------------------------------------- painting

    pub fn scene(&self, view: View) -> Scene {
        let (a, b) = self.visible(view);
        // a page rendered in the other look is not shown: plain paper until the right one comes
        let pages = (a..=b)
            .map(|p| (self.page_rect(view, p), self.images.get(&p).filter(|(_, d, _)| *d == self.dark).map(|(_, _, i)| i.clone())))
            .collect();
        let highlights = self
            .state
            .highlights
            .iter()
            .filter(|h| h.page >= a && h.page <= b)
            .flat_map(|h| h.rects.iter().map(move |&r| self.to_window(view, h.page, r)))
            .collect();
        let marks = self
            .marks
            .iter()
            .filter(|m| m.page >= a && m.page <= b)
            .flat_map(|m| {
                let a = mark_alpha(m);
                m.rects.iter().map(move |&r| (self.to_window(view, m.page, r), a))
            })
            .collect();
        let live = self.live.as_ref().filter(|l| l.pts.len() > 1).map(|l| {
            let c = self.crop(l.page);
            let k = self.page_rect(view, l.page).w / (c[2] - c[0]).max(1.0);
            let pts = l.pts.iter().map(|&(x, y)| {
                let r = self.to_window(view, l.page, [x, y, x, y]);
                (r.x, r.y)
            });
            (pts.collect(), 11.0 * k, l.erase)
        });
        Scene { pages, highlights, marks, live, sf: view.sf, dark: self.dark }
    }

    /// The agent's notes beside its marks, in the window.
    pub fn notes(&self, view: View) -> Vec<NoteAt> {
        let (a, b) = self.visible(view);
        self.marks
            .iter()
            .filter(|m| m.page >= a && m.page <= b)
            .filter_map(|m| {
                let text = m.note.clone()?;
                let last = self.to_window(view, m.page, *m.rects.last()?);
                let page = self.page_rect(view, m.page);
                Some(NoteAt { x: page.x + 12.0, y: last.y + last.h + 4.0, w: page.w - 24.0, text, alpha: mark_alpha(m) })
            })
            .collect()
    }

    // ------------------------------------------------------------------------------- the agent

    /// The reading since a time: pages read for a while, in runs, with how long.
    fn reading_since(&self, since: f64) -> String {
        let mut per: Vec<(usize, f64)> = Vec::new();
        for v in self.state.visits.iter().filter(|v| v.to > since) {
            let d = v.to - v.from.max(since);
            match per.iter_mut().find(|p| p.0 == v.page) {
                Some(p) => p.1 += d,
                None => per.push((v.page, d)),
            }
        }
        per.retain(|p| p.1 >= DWELL - 0.5);
        per.sort_by_key(|p| p.0);
        let mut runs: Vec<(usize, usize, f64)> = Vec::new();
        for (p, d) in per {
            match runs.last_mut() {
                Some(r) if r.1 + 1 == p => {
                    r.1 = p;
                    r.2 += d;
                }
                _ => runs.push((p, p, d)),
            }
        }
        let dur = |s: f64| if s < 90.0 { format!("{s:.0}s") } else { format!("{:.0} min", s / 60.0) };
        runs.iter()
            .map(|&(a, b, d)| if a == b { format!("p.{} ({})", a + 1, dur(d)) } else { format!("pp.{}-{} ({})", a + 1, b + 1, dur(d)) })
            .collect::<Vec<_>>()
            .join(", ")
    }

    fn highlight_lines<'a>(&self, hs: impl Iterator<Item = &'a Highlight>) -> Vec<String> {
        let t = now();
        hs.map(|h| {
            let ago = t - h.at;
            let ago = if ago < 90.0 { format!("{ago:.0}s ago") } else if ago < 5400.0 { format!("{:.0} min ago", ago / 60.0) } else { format!("{:.0} h ago", ago / 3600.0) };
            let text = if h.text.is_empty() { "(a figure or area with no text layer: book_look shows it)".to_owned() } else { format!("\"{}\"", h.text) };
            let by = if h.by_agent { ", yours" } else { "" };
            let note = h.note.as_ref().map_or(String::new(), |n| format!("\n  note: {n}"));
            format!("- p.{} [{ago}, id {}{by}]: {text}{note}", h.page + 1, h.id)
        })
        .collect()
    }

    /// What has happened in the book since the agent's last look: (new highlights, any reading).
    pub fn news(&self) -> (usize, bool) {
        let since = self.state.told_at;
        let n = self.state.highlights.iter().filter(|h| h.at > since).count();
        (n, self.state.visits.iter().any(|v| v.to > since && v.to - v.from >= DWELL))
    }

    /// What the agent hears about the book with a message. `where_` says where the book is for the
    /// human (showing, behind another face of the panel, closed). Marks the agent as told.
    pub fn context(&mut self, view: Option<View>, where_: &str) -> String {
        let since = self.state.told_at;
        let mut out = format!("\n\n<book>\nThe human has a book open in the side panel ({where_}): \"{}\" ({}, {} pages).", self.title, self.path.display(), self.pages());
        if let Some(v) = view {
            let page = self.page(v);
            let (a, b) = self.visible(v);
            out.push_str(&format!(" They are on {}; pages {}-{} are on screen.", self.page_name(page), a + 1, b + 1));
        } else {
            let page = self.page_at(self.scroll);
            out.push_str(&format!(" It is open at {}.", self.page_name(page)));
        }
        let reading = self.reading_since(if since > 0.0 { since } else { now() - 3600.0 });
        if !reading.is_empty() {
            out.push_str(&format!("\nSince your last look they read {reading}."));
        }
        let fresh: Vec<&Highlight> = self.state.highlights.iter().filter(|h| h.at > since).collect();
        if fresh.is_empty() {
            out.push_str("\nNo new highlights.");
        } else {
            out.push_str(&format!("\nThey highlighted ({}):\n{}", fresh.len(), self.highlight_lines(fresh.into_iter()).join("\n")));
        }
        out.push_str("\nPages are numbered from 1 as in the PDF (printed page numbers can differ). Use book_highlights, book_read and book_look to see more; book_mark to point at a passage; book_goto to turn there.\n</book>");
        self.state.prev_told_at = self.state.told_at;
        self.state.told_at = now();
        self.changed.get_or_insert_with(Instant::now);
        out
    }

    /// A page number from the agent (1-based) as an index, checked.
    fn page_arg(&self, payload: &Value, key: &str) -> Result<Option<usize>, String> {
        match payload.get(key).and_then(Value::as_f64) {
            None => Ok(None),
            Some(p) if p >= 1.0 && (p as usize) <= self.pages() => Ok(Some(p as usize - 1)),
            Some(p) => Err(format!("there is no page {p}: the book has pages 1-{}", self.pages())),
        }
    }

    /// The agent's `book_*` tools (all but book_open, which the panel does).
    pub fn op(&mut self, op: &str, payload: &Value, view: Option<View>) -> Value {
        match self.op_inner(op, payload, view) {
            Ok(v) => v,
            Err(e) => json!({"ok": false, "error": e}),
        }
    }

    fn op_inner(&mut self, op: &str, payload: &Value, view: Option<View>) -> Result<Value, String> {
        let summary = |s: String| Ok(json!({"ok": true, "summary": s}));
        match op {
            "book_status" => {
                let mut s = format!("\"{}\" ({}), {} pages.", self.title, self.path.display(), self.pages());
                match view {
                    Some(v) => {
                        let page = self.page(v);
                        let (a, b) = self.visible(v);
                        s.push_str(&format!(" The human is on {} and can see pages {}-{}.", self.page_name(page), a + 1, b + 1));
                    }
                    None => {
                        let page = self.page_at(self.scroll);
                        s.push_str(&format!(" The book is not on screen right now; it is open at {}.", self.page_name(page)));
                    }
                }
                let hour = self.reading_since(now() - 3600.0);
                s.push_str(&format!("\nRead in the last hour: {}.", if hour.is_empty() { "nothing" } else { &hour }));
                let recent = self.reading_since(self.state.prev_told_at.max(now() - 86400.0));
                if !recent.is_empty() && recent != hour {
                    s.push_str(&format!("\nRead since your previous turn: {recent}."));
                }
                let new = self.state.highlights.iter().filter(|h| h.at > self.state.prev_told_at).count();
                s.push_str(&format!("\n{} highlight(s) in all, {new} since your previous turn.", self.state.highlights.len()));
                summary(s)
            }
            "book_highlights" => {
                let page = self.page_arg(payload, "page")?;
                let since = match payload.get("since").and_then(Value::as_str).unwrap_or("all") {
                    "last_turn" | "turn" => self.state.prev_told_at,
                    "hour" => now() - 3600.0,
                    "today" => now() - 86400.0,
                    _ => 0.0,
                };
                let mut hs: Vec<&Highlight> = self.state.highlights.iter().filter(|h| h.at > since && page.is_none_or(|p| h.page == p)).collect();
                hs.sort_by(|a, b| a.page.cmp(&b.page).then(a.at.total_cmp(&b.at)));
                let lim = payload.get("limit").and_then(Value::as_u64).unwrap_or(80) as usize;
                let n = hs.len();
                let lines = self.highlight_lines(hs.into_iter().take(lim));
                let what = match page {
                    Some(p) => format!(" on page {}", p + 1),
                    None => String::new(),
                };
                if n == 0 {
                    return summary(format!("No highlights{what}{}.", if since > 0.0 { " in that time" } else { "" }));
                }
                let more = if n > lim { format!("\n({} more; pass a page or a larger limit)", n - lim) } else { String::new() };
                summary(format!("{n} highlight(s){what}:\n{}{more}", lines.join("\n")))
            }
            "book_read" => {
                let start = self.page_arg(payload, "start")?.or_else(|| view.map(|v| self.page(v))).unwrap_or(0);
                let end = self.page_arg(payload, "end")?.unwrap_or(start).max(start).min(start + 19);
                let out = Command::new("pdftotext")
                    .args(["-layout", "-f", &(start + 1).to_string(), "-l", &(end + 1).to_string()])
                    .arg(&self.path)
                    .arg("-")
                    .output()
                    .map_err(|e| format!("pdftotext: {e}"))?;
                let text = String::from_utf8_lossy(&out.stdout);
                let mut s = String::new();
                for (i, page) in text.split('\u{c}').enumerate().take(end - start + 1) {
                    let name = self.page_name(start + i);
                    s.push_str(&format!("\n--- {name} ---\n{}\n", page.trim_end()));
                }
                if s.trim().is_empty() || text.trim().is_empty() {
                    return summary(format!("Pages {}-{} have no text layer (scanned?); use book_look to see them.", start + 1, end + 1));
                }
                summary(s)
            }
            "book_look" => {
                let page = self.page_arg(payload, "page")?.or_else(|| view.map(|v| self.page(v))).unwrap_or(0);
                let png = self.page_png(page, 1100).ok_or("could not render the page")?;
                let name = self.page_name(page);
                Ok(json!({
                    "ok": true,
                    "summary": format!("The human's {name} as an image, their highlights in yellow."),
                    "image": base64::engine::general_purpose::STANDARD.encode(png),
                }))
            }
            "book_goto" => {
                let page = self.page_arg(payload, "page")?.ok_or("which page?")?;
                self.goto(page);
                summary(format!("Turned to {}.", self.page_name(page)))
            }
            "book_mark" => {
                if payload.get("clear").and_then(Value::as_bool).unwrap_or(false) {
                    self.marks.clear();
                }
                let quote = payload.get("quote").and_then(Value::as_str).unwrap_or("").trim().to_owned();
                if quote.is_empty() {
                    return summary("Cleared your marks.".to_owned());
                }
                let (page, words, near) = self.find_passage(payload, &quote, view)?;
                let secs = payload.get("seconds").and_then(Value::as_f64).map_or(MARK_SECS, |s| s as f32).clamp(2.0, MARK_MAX);
                let rects = line_rects(&words);
                if let Some(v) = view {
                    self.reveal(v, page, rects[0]);
                } else {
                    self.target = Some((self.unit_y(page, rects[0][1]) - 120.0).max(0.0));
                }
                let note = payload.get("note").and_then(Value::as_str).map(|s| s.trim().to_owned()).filter(|s| !s.is_empty());
                self.marks.push(Mark { page, rects, note, born: Instant::now(), until: Instant::now() + Duration::from_secs_f32(secs) });
                let moved = if page != near { format!(" (found on page {}, not {})", page + 1, near + 1) } else { String::new() };
                let shown = if view.is_some() { "" } else { " The book is not on screen right now, so they will see it when they open it." };
                summary(format!("Marked \"{}\" on {}{moved} for {secs:.0}s.{shown}", words_text(&words), self.page_name(page)))
            }
            "book_highlight" => {
                let quote = payload.get("quote").and_then(Value::as_str).unwrap_or("").trim().to_owned();
                if quote.is_empty() {
                    return Err("which words? quote them as printed".to_owned());
                }
                let (page, words, near) = self.find_passage(payload, &quote, view)?;
                let rects = line_rects(&words);
                let text = words_text(&words);
                if let Some(v) = view {
                    self.reveal(v, page, rects[0]);
                }
                let id = self.add_highlight(page, text.clone(), rects, true);
                if let Some(n) = payload.get("note").and_then(Value::as_str) {
                    if let Some(h) = self.state.highlights.iter_mut().find(|h| h.id == id) {
                        h.note = Some(n.trim().to_owned()).filter(|n| !n.is_empty());
                    }
                    if let Some(Change::Added(hs)) = self.undo.last_mut() {
                        hs[0].note = Some(n.trim().to_owned()).filter(|n| !n.is_empty());
                    }
                }
                let moved = if page != near { format!(" (found on page {}, not {})", page + 1, near + 1) } else { String::new() };
                summary(format!("Highlighted \"{text}\" on {}{moved} (id {id}). It stays, like the human's own; they can undo it.", self.page_name(page)))
            }
            "book_unhighlight" => {
                let mut ids: Vec<u64> = payload.get("ids").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_u64).collect()).unwrap_or_default();
                ids.extend(payload.get("id").and_then(Value::as_u64));
                if let Some(p) = self.page_arg(payload, "page")?.filter(|_| ids.is_empty() && payload.get("all_on_page").and_then(Value::as_bool) == Some(true)) {
                    ids = self.state.highlights.iter().filter(|h| h.page == p).map(|h| h.id).collect();
                }
                if ids.is_empty() {
                    return Err("which highlights? give their ids (book_highlights lists them), or a page with all_on_page".to_owned());
                }
                let gone = self.remove_highlights(&ids);
                if gone.is_empty() {
                    return Err(format!("no highlight has id {ids:?}"));
                }
                summary(format!("Removed {} highlight(s):\n{}", gone.len(), self.highlight_lines(gone.iter()).join("\n")))
            }
            "book_note" => {
                let id = payload.get("id").and_then(Value::as_u64).ok_or("which highlight? its id (book_highlights lists them)")?;
                let note = payload.get("note").and_then(Value::as_str).map(str::to_owned);
                if self.highlight(id).is_none() {
                    return Err(format!("no highlight has id {id}"));
                }
                if !self.set_note(id, note.clone()) {
                    return summary("The note is already that.".to_owned());
                }
                summary(match note.filter(|n| !n.trim().is_empty()) {
                    Some(n) => format!("Wrote the note on highlight {id}: {n}"),
                    None => format!("Removed the note on highlight {id}."),
                })
            }
            "book_undo" | "book_redo" => {
                let n = payload.get("times").and_then(Value::as_u64).unwrap_or(1).clamp(1, 50);
                let mut done = Vec::new();
                for _ in 0..n {
                    match if op == "book_undo" { self.undo() } else { self.redo() } {
                        Some(Step::Undid(w)) => done.push(format!("undid {w}")),
                        Some(Step::Redid(w)) => done.push(format!("redid {w}")),
                        None => break,
                    }
                }
                if done.is_empty() {
                    return summary(format!("Nothing to {}.", if op == "book_undo" { "undo" } else { "redo" }));
                }
                summary(format!("{}.", done.join("; ")))
            }
            "book_view" => {
                let mut said = Vec::new();
                if let Some(t) = payload.get("trim").and_then(Value::as_bool) {
                    self.set_trim(t);
                    said.push(if t { "margins trimmed".to_owned() } else { "full pages".to_owned() });
                }
                if let Some(z) = payload.get("zoom").and_then(Value::as_f64) {
                    self.set_zoom(z as f32);
                    said.push(format!("zoom {:.0}%", self.zoom() * 100.0));
                }
                if let Some(d) = payload.get("scroll").and_then(Value::as_f64) {
                    match view {
                        Some(v) => {
                            let page = v.body.h - 2.0 * MARGIN;
                            self.scroll_by(v, d as f32 * page);
                            said.push(format!("scrolled to {}", self.page_name(self.page(v))));
                        }
                        None => said.push("not scrolled: the book is not on screen".to_owned()),
                    }
                }
                summary(if said.is_empty() { "Nothing changed (give trim, zoom or scroll).".to_owned() } else { format!("Book: {}.", said.join(", ")) })
            }
            other => Err(format!("unknown op {other}")),
        }
    }

    /// A quoted passage on the page named in `payload` (or the one on screen), or a neighbour:
    /// (its page, its words, the page asked for).
    fn find_passage(&mut self, payload: &Value, quote: &str, view: Option<View>) -> Result<(usize, Vec<Word>, usize), String> {
        let near = self.page_arg(payload, "page")?.or_else(|| view.map(|v| self.page(v))).unwrap_or(0);
        let nth = payload.get("occurrence").and_then(Value::as_u64).map_or(0, |n| n.saturating_sub(1) as usize);
        // The page named first, then its neighbours (page numbers are easy to get off by one).
        let order = [0i64, 1, -1, 2, -2];
        let found = order.iter().find_map(|d| {
            let p = near as i64 + d;
            if p < 0 || p as usize >= self.pages() {
                return None;
            }
            let words = self.words(p as usize);
            find_quote(&words, quote, nth).map(|(a, b)| (p as usize, words[a..=b].to_vec()))
        });
        let (page, words) = found.ok_or_else(|| {
            format!(
                "\"{quote}\" is not on page {} or the pages around it (quote the page's words exactly, a short phrase is enough; book_read shows the text)",
                near + 1
            )
        })?;
        Ok((page, words, near))
    }

    /// A page as a PNG `w` px wide, with the human's highlights washed over it.
    fn page_png(&self, page: usize, w: u32) -> Option<Vec<u8>> {
        let (pw, ph) = self.sizes[page];
        let h = (w as f32 * ph / pw).round() as u32;
        let (w, h, rgb) = render_rgb(&self.path, page, w, h, [0.0, 0.0, pw, ph], (pw, ph))?;
        let mut img = image::RgbImage::from_raw(w, h, rgb)?;
        let k = w as f32 / pw;
        for hl in self.state.highlights.iter().filter(|hl| hl.page == page) {
            for r in &hl.rects {
                let (x0, y0) = ((r[0] * k).max(0.0) as u32, (r[1] * k).max(0.0) as u32);
                let (x1, y1) = (((r[2] * k) as u32).min(w), ((r[3] * k) as u32).min(h));
                for y in y0..y1 {
                    for x in x0..x1 {
                        // multiply by a warm yellow, as a highlighter does
                        let p = img.get_pixel_mut(x, y);
                        p[0] = (p[0] as u32 * 255 / 255) as u8;
                        p[1] = (p[1] as u32 * 226 / 255) as u8;
                        p[2] = (p[2] as u32 * 120 / 255) as u8;
                    }
                }
            }
        }
        let mut png = Vec::new();
        img.write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png).ok()?;
        Some(png)
    }
}

/// Whether a point (page points) is on a highlight, give or take `slack`.
fn hit(h: &Highlight, x: f32, y: f32, slack: f32) -> bool {
    h.rects.iter().any(|r| x >= r[0] - slack && x <= r[2] + slack && y >= r[1] - slack && y <= r[3] + slack)
}

fn mark_alpha(m: &Mark) -> f32 {
    let born = m.born.elapsed().as_secs_f32();
    let left = m.until.saturating_duration_since(Instant::now()).as_secs_f32();
    (born / 0.35).min(1.0).min(left / 0.9).clamp(0.0, 1.0)
}

/// Paint the book: pages on a sunken ground, highlights, the agent's marks, the stroke being drawn.
/// Colors are 0xRRGGBB.
pub fn paint(scene: &Scene, window: &mut Window, edge: u32, highlight: u32, mark: u32) {
    let rect = |r: &Rect| Bounds { origin: point(px(r.x), px(r.y)), size: size(px(r.w), px(r.h)) };
    let color = |c: u32, a: f32| rgba((c << 8) | (a.clamp(0.0, 1.0) * 255.0) as u32);
    for (r, img) in &scene.pages {
        window.paint_quad(fill(rect(&Rect::new(r.x - 1.0, r.y - 1.0, r.w + 2.0, r.h + 2.0)), color(edge, 1.0)));
        window.paint_quad(fill(rect(r), color(if scene.dark { DARK_PAPER } else { 0xffffff }, 1.0)));
        if let Some(img) = img {
            // On the device pixel grid: a fractional edge makes the sampler smear text (see papier).
            let sf = scene.sf.max(0.5);
            let sz = img.size(0);
            let b = Bounds {
                origin: point(px((r.x * sf).round() / sf), px((r.y * sf).round() / sf)),
                size: size(px(i32::from(sz.width) as f32 / sf), px(i32::from(sz.height) as f32 / sf)),
            };
            let _ = window.paint_image(b, Default::default(), img.clone(), 0, false);
        }
    }
    let wash = if scene.dark { 0.30 } else { 0.36 };
    for r in &scene.highlights {
        window.paint_quad(fill(rect(r), color(highlight, wash)));
    }
    for (r, a) in &scene.marks {
        window.paint_quad(fill(rect(r), color(mark, 0.26 * a)));
        window.paint_quad(fill(rect(&Rect::new(r.x, r.y + r.h - 1.0, r.w, 2.0)), color(mark, 0.85 * a)));
    }
    if let Some((pts, w, erase)) = &scene.live {
        if !erase {
            let mut pb = PathBuilder::stroke(px(*w));
            pb.move_to(point(px(pts[0].0), px(pts[0].1)));
            for &(x, y) in &pts[1..] {
                pb.line_to(point(px(x), px(y)));
            }
            if let Ok(path) = pb.build() {
                window.paint_path(path, color(highlight, 0.4));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const XML: &str = r#"<page width="531" height="666"><flow><block>
        <line xMin="10" yMin="100" xMax="200" yMax="110">
          <word xMin="10.0" yMin="100.0" xMax="40.0" yMax="110.0">Fault</word>
          <word xMin="42.0" yMin="100.0" xMax="90.0" yMax="110.0">tolerance&#8212;A</word>
          <word xMin="92.0" yMin="100.0" xMax="140.0" yMax="110.0">sys-</word>
        </line>
        <line xMin="10" yMin="112" xMax="200" yMax="122">
          <word xMin="10.0" yMin="112.0" xMax="40.0" yMax="122.0">tem</word>
          <word xMin="42.0" yMin="112.0" xMax="60.0" yMax="122.0">&amp;</word>
          <word xMin="62.0" yMin="112.0" xMax="99.0" yMax="122.0">runs.</word>
        </line></block></flow>
        <flow><block><line><word xMin="250" yMin="640" xMax="258" yMax="650">5</word></line></block></flow></page>"#;

    #[test]
    fn words_parse_with_lines_and_entities() {
        let w = parse_bbox(XML);
        assert_eq!(w.len(), 7);
        assert_eq!(w[1].text, "tolerance—A");
        assert_eq!(w[4].text, "&");
        assert_eq!((w[2].line, w[3].line), (1, 2));
        assert_eq!(w[0].r, [10.0, 100.0, 40.0, 110.0]);
    }

    #[test]
    fn quotes_match_across_hyphens_and_punctuation() {
        let w = parse_bbox(XML);
        assert_eq!(find_quote(&w, "tolerance - a system", 0), Some((1, 3)));
        assert_eq!(find_quote(&w, "System & runs", 0), Some((2, 5)));
        assert_eq!(find_quote(&w, "nowhere", 0), None);
        assert_eq!(words_text(&w[1..=3]), "tolerance—A system");
    }

    #[test]
    fn a_stroke_snaps_to_the_run_of_words_it_crossed() {
        let w = parse_bbox(XML);
        // along the first line from "tolerance" to "sys-", then down onto "tem"
        let pts = [(50.0, 105.0), (100.0, 105.5), (130.0, 106.0), (30.0, 117.0)];
        assert_eq!(snap(&w, &pts), Some((1, 3)));
        let rects = line_rects(&w[1..=3]);
        assert_eq!(rects.len(), 2);
        // nothing printed there
        assert_eq!(snap(&w, &[(300.0, 300.0), (350.0, 301.0)]), None);
    }

    #[test]
    fn the_printed_page_number_is_found_in_the_margin() {
        assert_eq!(printed_label(&parse_bbox(XML), 666.0).as_deref(), Some("5"));
    }

    #[test]
    fn ppm_parses() {
        let mut d = b"P6\n# c\n2 1\n255\n".to_vec();
        d.extend_from_slice(&[255, 0, 0, 0, 0, 255]);
        let (w, h, px) = parse_ppm(&d).unwrap();
        assert_eq!((w, h), (2, 1));
        assert_eq!(&px[..3], &[255, 0, 0]);
    }
}

#[cfg(test)]
mod check {
    /// PDF=book.pdf cargo test book::check -- --ignored --nocapture
    #[test]
    #[ignore]
    fn a_real_book() {
        use serde_json::json;
        // The book's state goes to a scratch HOME, not the real one.
        let home = std::env::temp_dir().join(format!("sketchpad-book-check-{}", std::process::id()));
        unsafe { std::env::set_var("HOME", &home) };
        let pdf = std::path::PathBuf::from(std::env::var("PDF").unwrap());
        let mut b = super::Reader::open(&pdf).unwrap();
        let view = super::View { body: crate::ui::Rect::new(800.0, 50.0, 700.0, 900.0), sf: 2.0, zoom: 1.0 };
        b.goto(29);
        for _ in 0..40 {
            b.tick(Some(view), true);
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        println!("page {} pages {}", b.page(view), b.pages());
        // drag the highlighter along the first body line of the page
        let words = b.words(29);
        let w = words.iter().find(|w| w.text.len() > 4 && w.r[1] > 80.0).unwrap().clone();
        let r = b.to_window(view, 29, w.r);
        let y = r.y + r.h / 2.0;
        for i in 0..12 {
            b.pen(view, r.x + i as f32 * 20.0, y, true, false);
        }
        match b.pen(view, r.x + 240.0, y, false, false) {
            Some(super::PenUp::Highlighted(t)) => println!("highlighted: {t:?}"),
            _ => panic!("no highlight"),
        }
        for (op, p) in [
            ("book_status", json!({})),
            ("book_highlights", json!({"page": 30})),
            ("book_mark", json!({"page": 30, "quote": "Fault tolerance", "note": "this one"})),
            ("book_mark", json!({"page": 29, "quote": "fault-tolerance"})),
            ("book_read", json!({"start": 30})),
        ] {
            let v = b.op(op, &p, Some(view));
            let s = v.to_string();
            println!("{op}: {}\n", &s[..s.len().min(700)]);
        }
        let v = b.op("book_look", &json!({"page": 30}), Some(view));
        assert!(v["image"].as_str().unwrap().len() > 10_000);
        let marks = b.marks.len();
        // undo, redo, a right click, and the agent doing the same
        let n = b.state.highlights.len();
        assert!(matches!(b.undo(), Some(super::Step::Undid(_))));
        assert_eq!(b.state.highlights.len(), n - 1);
        assert!(matches!(b.redo(), Some(super::Step::Redid(_))));
        assert_eq!(b.state.highlights.len(), n);
        let id = b.highlight_at(view, r.x + 4.0, y).expect("a highlight under the click");
        assert_eq!(b.remove_highlights(&[id]).len(), 1);
        assert!(b.highlight_at(view, r.x + 4.0, y).is_none());
        b.undo();
        assert_eq!(b.highlight_at(view, r.x + 4.0, y), Some(id));
        let quote: String = words.iter().filter(|w| w.r[1] > 80.0).take(3).map(|w| w.text.clone()).collect::<Vec<_>>().join(" ");
        for (op, p) in [
            ("book_highlight", json!({"page": 30, "quote": quote})),
            ("book_undo", json!({"times": 2})),
            ("book_redo", json!({})),
            ("book_note", json!({"id": id, "note": "the key idea"})),
            ("book_highlights", json!({})),
            ("book_undo", json!({})),
            ("book_unhighlight", json!({"ids": [id]})),
            ("book_view", json!({"zoom": 1.5, "trim": false})),
            ("book_highlights", json!({})),
        ] {
            let v = b.op(op, &p, Some(view));
            assert_eq!(v["ok"], true, "{op}: {v}");
            println!("{op}: {}\n", v["summary"]);
        }
        assert_eq!(marks, 2);
        drop(b);
        let _ = std::fs::remove_dir_all(home);
    }
}

#[cfg(test)]
mod look {
    /// PDF=book.pdf PAGE=36 OUT=dir cargo test book::look -- --ignored --nocapture
    #[test]
    #[ignore]
    fn trimmed_and_dark() {
        let pdf = std::path::PathBuf::from(std::env::var("PDF").unwrap());
        let page: usize = std::env::var("PAGE").unwrap().parse::<usize>().unwrap() - 1;
        let out = std::path::PathBuf::from(std::env::var("OUT").unwrap());
        let sizes = super::page_sizes(&pdf).unwrap();
        let t = std::time::Instant::now();
        let crops = super::find_crops(&pdf, &sizes);
        println!("crops {crops:?} in {:?}", t.elapsed());
        let (w, h) = sizes[page];
        let c = crops.map(|c| c[page % 2]).unwrap_or([0.0, 0.0, 1.0, 1.0]);
        let crop = [c[0] * w, c[1] * h, c[2] * w, c[3] * h];
        let pw = 900u32;
        let ph = (pw as f32 * (crop[3] - crop[1]) / (crop[2] - crop[0])).round() as u32;
        for dark in [false, true] {
            let t = std::time::Instant::now();
            let (rw, rh, mut rgb) = super::render_rgb(&pdf, page, pw, ph, crop, (w, h)).unwrap();
            if dark {
                super::to_dark(&mut rgb, rw, rh);
            }
            println!("{rw}x{rh} dark={dark} in {:?}", t.elapsed());
            image::RgbImage::from_raw(rw, rh, rgb).unwrap().save(out.join(format!("page-{dark}.png"))).unwrap();
        }
    }
}
